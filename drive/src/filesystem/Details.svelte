<script lang="ts">
  import { untrack } from "svelte";
  import { Download, History, LockKeyholeOpen, RotateCcw, Server, Trash2 } from "@lucide/svelte";
  import { date,readable } from "../common";
  import Button from "../ui/Button.svelte";
  import IconButton from "../ui/IconButton.svelte";
  import Modal from "../ui/Modal.svelte";
  import Spinner from "../ui/Spinner.svelte";
  import Storage from "./Storage.svelte";
  import Migration from "./Migration.svelte";
  import { reason,target,validate } from "./client";
  import type { Browser } from "./browser.svelte";
  import type { Dialog } from "./dialogs";
  import type { Library,Version } from "./types";
  import Move from "./Move.svelte";
  import type { Hold } from "../drive-state.svelte";
  import Unsaved from "./Unsaved.svelte";

  let {browser,library,dialog,hold,close,success}:{
    hold:Hold;browser:Browser;library:Library;dialog:Dialog;close:()=>void;success:(text:string)=>void;
  }=$props();
  const file=$derived("file" in dialog?dialog.file:undefined);
  const titles={info:"About this library",empty:"Empty library trash?",folder:"New folder",note:"New text file",
    delete:"Move to library trash?",purge:"Delete forever?",rename:"Rename",move:"Move to folder",
    restore:"Restore from trash",versions:"Version history",preview:"Preview"};
  const buttons={info:"Done",empty:"Delete permanently",folder:"Create folder",note:"Save file",delete:"Move to trash",
    purge:"Delete forever",rename:"Rename",move:"Move here",restore:"Restore",versions:"Done",preview:"Done"};
  const danger=$derived(["delete","purge","empty"].includes(dialog.kind));
  let migration=$state(false);
  let name=$state(untrack(()=>file?.name??(dialog.kind==="note"?"Untitled.md":"")));
  let text=$state("");
  let error=$state("");
  let busy=$state(false);
  let unsaved=$state<ReturnType<typeof Unsaved>>();
  const draft=$derived(dialog.kind==="note" && !!text);
  const dismiss=()=>draft?unsaved?.ask():close();
  let folder=$state<number>();
  let root=$state(false);
  let versions=$state.raw<Version[]>();
  let restore=$state.raw<Version>();
  const saved=$derived(versions?.filter(v=>v.version!==file?.version)??[]);

  $effect(()=>{
    if(dialog.kind!=="versions" || !file)return;
    const ref=target(file);
    void browser.api.request({op:"versions",target:ref},"versions")
      .then(result=>versions=result.versions).catch(e=>{error=reason(e);versions=[];});
  });

  async function download(v?:Version){
    if(!file || busy)return;
    busy=true;
    error="";
    try{await browser.download(file,v);}
    catch(e){if((e as Error).name!=="AbortError")error=reason(e);}
    finally{busy=false;}
  }
  async function submit(e:SubmitEvent){
    e.preventDefault();
    if(busy)return;
    busy=true;
    error="";
    try{
      const client=browser.api;
      switch(dialog.kind){
        case "folder":
          await client.request({op:"mkdir",name:validate(name),parent:browser.parent},"entry");
          success("Folder created");break;
        case "note":
          await browser.write(validate(name),new Blob([text]));
          close();return;
        case "empty":
          await client.request({op:"emptyTrash",revision:dialog.revision},"done");
          success("Library trash emptied");break;
        case "delete":
          await client.request({op:"delete",target:target(dialog.file)},"entry");
          success("Moved to library trash");break;
        case "purge":
          await client.request({op:"purge",target:target(dialog.file)},"done");
          success("Permanently deleted");break;
        case "rename":case "move":
          await client.request({op:"move",target:target(dialog.file),parent:folder??dialog.file.parent,name:validate(name)},"entry");
          success(dialog.kind==="move"?"Moved to folder":"Name updated");break;
        case "restore":
          await client.request({op:"restore",target:target(dialog.file),parent:root?0:undefined,name:validate(name)},"entry");
          success("Restored from library trash");break;
        case "versions":
          if(restore){
            await client.request({op:"restore",target:target(dialog.file),version:restore.version,
              ...(dialog.file.deleted!==null?{name:validate(name),parent:root?0:undefined}:{})},"entry");
            success("Saved the restored version");
            break;
          }
          close();return;
        default:close();return;
      }
      close();
      void browser.refresh();
    }catch(e){
      if((e as Error).name!=="AbortError")error=reason(e);
    }finally{busy=false;}
  }
</script>

{#snippet restoreFields()}
  <label>Restore as<input required data-focus bind:value={name}/></label>
  {#if file?.parent}
    <label class="inline"><input type="checkbox" bind:checked={root}/>Restore to the top of {library.name}</label>
  {/if}
{/snippet}

<Modal title={migration?"Library migration":restore?"Restore version?":titles[dialog.kind]} onClose={dismiss} {busy}
  class={dialog.kind==="note"||dialog.kind==="versions"||dialog.kind==="info"?"library-wide":""}>
  <form onsubmit={submit}>
    {#if dialog.kind==="info"}
      <div class="host"><Server size={22}/><strong><bdi>{library.name}</bdi></strong><span class="view-only">{library.access}</span></div>
      {#if migration && library.access==="owner"}
        <Migration client={browser.api}/>
      {:else}
      <p>This folder is shared with applications on the host. Anyone with access on the server can read the original files and file names.</p>
      <p>{library.history==="full"
        ?"The server saves a copy of each file version it observes. Changes between scans may be missed."
        :"Sync keeps previous versions when you replace files here. Deletions go to library trash. Changes made in other apps may have no saved copy."}</p>
      <p>Up to {library.keep} earlier {library.keep===1?"version":"versions"} per file. {#if library.trashDays}Trash is cleared after {library.trashDays} {library.trashDays===1?"day":"days"}.{/if} Files in this library require an online connection.</p>
      {#if library.access==="owner"}<Storage client={browser.api}/>{/if}
      {/if}
    {:else if dialog.kind==="folder" || dialog.kind==="rename" || dialog.kind==="note"}
      <label>{dialog.kind==="folder"?"Folder name":dialog.kind==="note"?"File name":"Name"}
        <input required data-focus bind:value={name} autocomplete="off"/>
      </label>
      {#if dialog.kind==="note"}
        <label>Text<textarea bind:value={text} rows="12" placeholder="Start writing…"></textarea></label>
        <p class="inline"><LockKeyholeOpen size={15}/>Unencrypted on server</p>
      {/if}
    {:else if dialog.kind==="move"}
      <p>Choose a destination for <strong><bdi>{dialog.file.name}</bdi></strong>.</p>
      <Move {browser} file={dialog.file} bind:parent={folder}/>
    {:else if dialog.kind==="restore"}
      {@render restoreFields()}
    {:else if dialog.kind==="delete"}
      <p><strong><bdi>{dialog.file.name}</bdi></strong> will also disappear from the server folder and other apps using it.
        {#if dialog.file.kind==="folder"}This includes everything inside the folder.{/if}</p>
      <p>{#if library.trashDays}Library trash automatically removes items after {library.trashDays} {library.trashDays===1?"day":"days"}. The owner can remove them sooner.{:else}You can restore it until the library owner empties the trash.{/if}</p>
    {:else if dialog.kind==="empty" || dialog.kind==="purge"}
      <p>{#if dialog.kind==="empty"}
        Permanently delete all <strong>{dialog.count} {dialog.count===1?"item":"items"}</strong> in the trash for <strong><bdi>{library.name}</bdi></strong>?
      {:else}
        Permanently delete <strong><bdi>{dialog.file.name}</bdi></strong> and its saved versions?
      {/if}</p>
      <p>All retained copies and folder contents in this selection will be removed for everyone using this library. This cannot be undone.</p>
    {:else if dialog.kind==="versions" && file}
      {#if restore}
        <p>Restore <strong><bdi>{file.name}</bdi></strong> from {date(restore.modified,true)} ({readable(restore.size)})?</p>
        {#if file.deleted!==null}{@render restoreFields()}{:else}<p>The current file will become a previous version.</p>{/if}
      {:else}
        <div class="inline"><History size={18}/><strong><bdi>{file.name}</bdi></strong></div>
        <div class="versions">
          {#if file.deleted===null || file.recoverable}
            <div class="version"><span>{date(file.modified,true)} <small>{readable(file.size)} · {file.deleted!==null?"Deleted":"Current"}</small></span>
              <IconButton label="Download current version" disabled={busy} onclick={()=>download()}><Download size={18}/></IconButton>
            </div>
          {/if}
          {#if versions===undefined}<Spinner/>
          {:else}
            {#each saved as version (version.version)}
              <div class="version">
                <span>{date(version.modified,true)}<small>{readable(version.size)}</small></span>
                {#if library.access!=="reader"}
                  <Button class="small" icon={RotateCcw} disabled={busy} onclick={()=>restore=version}>Restore</Button>
                {/if}
                <IconButton label="Download previous version" disabled={busy} onclick={()=>download(version)}><Download size={18}/></IconButton>
              </div>
            {:else}<p>No previous versions saved.</p>{/each}
          {/if}
        </div>
        <p>{library.history==="full"?"Includes changes detected in other apps.":"Only changes made through Sync retain previous versions."}</p>
      {/if}
    {/if}
    {#if error}<div class="notice error" role="alert">{error}</div>{/if}
    <div class="modal-actions">
      {#if restore}<Button disabled={busy} onclick={()=>{restore=undefined;error="";}}>Back</Button>
      {:else if dialog.kind!=="versions" && dialog.kind!=="info"}<Button disabled={busy} onclick={dismiss}>Cancel</Button>{/if}
      {#if dialog.kind==="info" && library.access==="owner"}
        <Button onclick={()=>migration=!migration}>{migration ? "Back to storage" : "Check migration"}</Button>
      {/if}
      <Button type="submit" class={danger?"danger":"primary"} icon={danger?Trash2:undefined}
        disabled={busy || (dialog.kind==="move" && (folder===undefined || folder===file?.parent))}>
        {#if busy}<Spinner size={15}/>{/if}{restore?"Restore version":buttons[dialog.kind]}
      </Button>
    </div>
  </form>
</Modal>
{#if draft}<Unsaved bind:this={unsaved} {hold} {close} {busy}/>{/if}
<style>
  form { display:flex; flex-direction:column; gap:16px; overflow-wrap:anywhere; min-width:0 }
  .host,.version { display:flex; align-items:center; gap:12px; font-size:14px; min-width:0 }
  .host span { text-transform:capitalize }
  .host strong,.version span { flex:1; min-width:0 }
  p { color:var(--muted); line-height:1.55 }
  strong {color:var(--ink)}
  .inline { flex-direction:row }
  .versions { max-height:43dvh; overflow:auto }
  .version { border-bottom:1px solid var(--line); padding:12px 0 }
  .version small { display:block; color:var(--muted); margin-top:4px }
  .versions p { padding:16px 0 }
  :global(dialog.library-wide) {width:min(590px,calc(100vw - 30px))}
</style>
