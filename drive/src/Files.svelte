<script lang="ts">
  import { CircleAlert } from "@lucide/svelte";
  import { onMount, tick, untrack } from "svelte";
  import { MediaQuery } from "svelte/reactivity";
  import { ambiguousTemplate, isCompound, supported } from "./office/formats";
  import { CircleCheck, CircleMinus, CircleX, HardDriveDownload } from "@lucide/svelte";
  import { Bot, NotebookPen, PanelsTopLeft, SquareTerminal } from "@lucide/svelte";
  import {
    ArrowDownToLine, Check, ChevronDown, ChevronRight, Cloud, CloudCheck, CloudOff, Copy, Download, FilePenLine,
    FilePlus2, FileText, FileUp, FolderInput, FolderOpen, FolderPlus, FolderUp, History, Info, LogOut, MailOpen,
    Menu as Burger, UserRoundPlus, MonitorSmartphone, RefreshCw, RotateCcw, Search, Share2, Star, StarOff, Trash2, Upload, X,
  } from "@lucide/svelte";
  import { canShareTabs } from "./tabs";
  import { message } from "./bridge";
  import { load, outdated, OutdatedError, warnBeforeLeaving } from "./release";
  import Outdated from "./Outdated.svelte";
  import { date, short } from "./common";
  import { canText, download, downloadZip, samples } from "./content";
  import { DriveState } from "./drive-state.svelte";
  import { anchor, type MenuAnchor, type Order } from "./library";
  import type { Session } from "./session";
  import { fromDrop, fromPicker, isAdmin, itemKey, reference, restoreItem, target, titles, writable, type UploadFile } from "./model";
  import { ROOT, type DocumentState, type Folder, type Item, type OfflineDatabase } from "./types";
  import Details from "./Details.svelte";
  import AppData from "./database/AppData.svelte";
  import { Client as DatabaseClient } from "./database/api";
  import DeveloperDialog from "./DeveloperDialog.svelte";
  import DocumentEditor from "./DocumentEditor.svelte";
  import SharedDocument from "./SharedDocument.svelte";
  import DeviceDialog from "./DeviceDialog.svelte";
  import Editor from "./Editor.svelte";
  import Empty from "./Empty.svelte";
  import JoinDialog from "./JoinDialog.svelte";
  import Library from "./Library.svelte";
  import LinkUnavailable from "./LinkUnavailable.svelte";
  import MachineDialog from "./MachineDialog.svelte";
  import Menu from "./Menu.svelte";
  import MoveDialog from "./MoveDialog.svelte";
  import NameDialog from "./NameDialog.svelte";
  import OfflineSummary from "./OfflineSummary.svelte";
  import { OfflineSaves, type OfflineSave } from "./offline-saves.svelte";
  import Option from "./Option.svelte";
  import Preview from "./Preview.svelte";
  import SharedFile from "./SharedFile.svelte";
  import ShareDialog from "./ShareDialog.svelte";
  import Sidebar from "./Sidebar.svelte";
  import SpaceDialog from "./SpaceDialog.svelte";
  import NativeFiles from "./NativeFiles.svelte";
  import VaultSetup from "./VaultSetup.svelte";
  import ServerLibrary from "./filesystem/Library.svelte";
  import SyncDialog from "./SyncDialog.svelte";
  import { needsAttention, syncSummary } from "./transfers";
  import TrashDialog from "./TrashDialog.svelte";
  import EmptyTrashDialog from "./EmptyTrashDialog.svelte";
  import VersionList from "./VersionList.svelte";
  import ViewsDialog from "./ViewsDialog.svelte";
  import ViewControls from "./ViewControls.svelte";
  import Brand from "./ui/Brand.svelte";
  import Button from "./ui/Button.svelte";
  import IconButton from "./ui/IconButton.svelte";
  import Modal from "./ui/Modal.svelte";
  import Privacy from "./ui/Privacy.svelte";
  import TransferTray from "./TransferTray.svelte";
  import Spinner from "./ui/Spinner.svelte";

  type Dialog = {kind:"sync" | "createSpace" | "unlock" | "devices" | "developer" | "views" | "leave"}
    | {kind:"apps"; database?:OfflineDatabase}
    | {kind:"folder" | "note" | "markdown" | "newDocument"; folder:Folder}
    | {kind:"join"; initial?:string}
    | {kind:"machines"; file?:Item}
    | {kind:"preview" | "document" | "versions" | "share" | "rename" | "info" | "copy"; file:Item}
    | {kind:"trash" | "move"; files:Item[]}
    | {kind:"discard"; files:Item[]; all:boolean; other:boolean};
  type Popover = {at:MenuAnchor} & ({kind:"user" | "upload"} | {kind:"file"; file:Item});
  const defaultOrder = {by:"name",reverse:false} as const;
  let {session,onLock,onRenew}: {session:Session; onLock:()=>void; onRenew:()=>void} = $props();

  const initialSession = untrack(() => session);
  const {bridge,viewer,link,home,account,join} = initialSession;
  const username=$derived(session.username);
  const drive = new DriveState(initialSession);
  type OfficeModule = typeof import("./office/Workspace.svelte").default;
  let Office=$state.raw<OfficeModule>();
  let workspace=$state.raw<ReturnType<OfficeModule>>();
  async function loadOffice(){
    Office??=(await load(()=>import("./office/Workspace.svelte"))).default;
    await tick();
    return workspace;
  }
  // The page already explains an update, with a button to reload.
  function report(err:unknown) { if (!(err instanceof OutdatedError)) drive.error=message(err); }
  async function office(run:(api:ReturnType<OfficeModule>)=>void,background=false) {
    try {
      const api=await loadOffice();
      if(api) run(api);
    } catch(err) {if(!background) report(err);}
  }
  async function startOffice(name:string) {
    const current=dialog;
    if (current?.kind!=="newDocument") return;
    const api=await loadOffice();
    if (api && dialog===current) {
      close();
      api.start(current.folder,name);
    }
  }
  async function copyDocument({runs,fields,items}:DocumentState) {
    const current=dialog;
    if (viewer || current?.kind!=="document") return;
    const api=await loadOffice();
    if (current!==dialog) return;
    api?.copyDocument({name:current.file.name,state:{runs,fields,items}},()=>{
      if (dialog===current) close();
    });
  }
  const loc = $derived(drive.loc);
  const library=$derived(!viewer?drive.library:undefined);
  let libraryFilter=$state("");
  let libraryView=$state.raw<ReturnType<typeof ServerLibrary>>();
  const spaces = $derived(drive.spaces);
  const here = $derived(drive.here);
  const files = $derived(drive.files);
  const status = $derived(drive.status);
  const rootSpace = $derived(spaces.get(home));
  const single = $derived(viewer && (rootSpace?.root?.kind === "file" || rootSpace?.root?.kind === "document"));
  const syncSpace = $derived(drive.current ?? rootSpace);
  const searching = $derived(!!drive.query.trim());
  const top = $derived(!loc.path.length);
  const spaceRoot = $derived(!viewer && loc.view==="drive" && drive.roots.some(s=>s.id===loc.path[0]?.space));
  const privateTransfers = $derived([...spaces.values()].every(space=>space.confidentiality==="e2ee"));
  const uploadEncrypted = $derived(drive.staging.adding
    ? spaces.get(drive.staging.adding.space)?.confidentiality==="e2ee"
    : privateTransfers);
  const view = $derived(searching ? "search" : top ? loc.view : "drive");
  // Search and aggregate views can mix spaces with different storage policies.
  const profile = $derived.by(() => {
    if (viewer) return rootSpace?.confidentiality;
    if (view === "drive") return drive.current?.confidentiality;
    const homeProfile = rootSpace?.confidentiality;
    return [...spaces.values()].every(s => s.confidentiality === homeProfile) ? homeProfile : undefined;
  });
  const compact = new MediaQuery("(max-width: 960px)"); // Matches the sidebar in drive.css.
  const adding = $derived.by(()=>{
    const file=drive.staging.adding;
    return file && view==="drive" && file.space===here.space && file.parent===here.node &&
      !files?.some(f=>f.name===file.name) ? file : undefined;
  });
  const title = $derived(searching ? "Search results" : viewer || !top ? here.name : titles[loc.view]);
  const canWrite = $derived(!viewer && view === "drive" && writable(drive.current) && drive.current?.root?.kind === "folder");
  const canEdit = (f:Item) => !viewer && writable(spaces.get(target(f).space));
  const canManage = (f:Item) => !viewer && f.id !== ROOT && writable(spaces.get(f.space));
  const canDiscard = (f:Item) => f.deleted && !f.discarded && !f.hiddenByParent &&
    canManage(f) && spaces.get(f.space)?.role === "owner";
  const eligible = $derived(view==="trash" ? files?.filter(canDiscard) ?? [] : []);
  const otherTrash = $derived(view==="trash" && !!files?.some(f=>!f.hiddenByParent && !canDiscard(f)));
  const canShare = (f:Item) => !f.homeRoot && canEdit(f) && isAdmin(spaces.get(target(f).space));
  let dialog = $state.raw<Dialog | null>(join ? {kind:"join",initial:join} : null);
  const appSpace = $derived(dialog?.kind==="apps" && dialog.database ? spaces.get(dialog.database.space) : syncSpace);
  let menu = $state.raw<Popover>();
  let toast = $state.raw<{text:string}>();
  let cancelledCopy = $state(false);
  let job = $state("");
  const offlineSaves = new OfflineSaves(bridge);
  let localQueues = $state(0);
  let gathering = $state(0);
  const queued = $derived(Math.max(localQueues,drive.staging.count));
  const canNotify = $derived(!job && !queued && !offlineSaves.items.length);
  let saving = $state(false);
  let skipped = $state.raw<string[]>([]);
  let grid = $state(true);
  let dropping = $state(false);
  let sort = $state.raw<Order>(defaultOrder);
  let selected = $state.raw(new Set<string>());
  let last = "";
  let drag = 0;
  let root = $state<HTMLDivElement>();
  let picker = $state<HTMLInputElement>();
  let folders = $state<HTMLInputElement>();
  let replace = $state<HTMLInputElement>();
  let replacing: Item | undefined;
  let find = $state<HTMLInputElement>();
  const picked = $derived(files?.filter(f => selected.has(itemKey(f))) ?? []);
  const allEditable = $derived(picked.every(canManage));
  const transfers = bridge.transfers;
  const tabs = bridge.tabs;
  const statusMessage = $derived(syncSummary(status, drive.paused, $transfers));

  function show(value: Dialog) {
    dialog = value;
    drive.drawer = false;
    if (value.kind === "devices") drive.pairing = false;
    if (value.kind === "sync" && status?.blocked) drive.reviewed = true;
    if (value.kind === "share" || value.kind === "join") drive.invitation = false;
  }
  const close = () => dialog = null;
  const success = (text:string) => { toast = {text}; };
  const act = {bridge,close,success,changed:() => { selected = new Set(); drive.changed(); }};

  onMount(() => { folders?.setAttribute("webkitdirectory",""); });
  // A foreground action can finish after a cancellation and keep the
  // notification hidden until its own confirmation replaces it.
  $effect(() => {
    if (!cancelledCopy || !canNotify) return;
    cancelledCopy = false;
    success("Offline copy cancelled");
  });
  $effect(() => {
    if (!toast) return;
    const t = setTimeout(() => toast = undefined,3400);
    return () => clearTimeout(t);
  });
  $effect(() => {
    void loc;
    libraryFilter="";
    void drive.query;
    root?.scrollTo(0,0);
    selected = new Set(); last = ""; menu = undefined;
  });
  $effect(() => { sort = view === "recent" ? {by:"modified",reverse:true} : defaultOrder; });

  function key(e: KeyboardEvent) {
    if (single || document.querySelector("dialog[open],[role=menu]") || drive.linkError) return;
    if (e.key === "Escape") {
      if (drive.drawer) drive.drawer = false;
      else if (library) { libraryFilter=""; find?.blur(); }
      else if (selected.size) selected = new Set();
      else { drive.query = ""; find?.blur(); }
      return;
    }
    if (e.target instanceof HTMLInputElement || e.target instanceof HTMLTextAreaElement) return;
    if (e.key === "/") { e.preventDefault(); find?.focus(); }
    if(library)return;
    if (e.key === "Delete" && picked.length && allEditable && !job) show({kind:"trash",files:picked});
    if ((e.metaKey || e.ctrlKey) && e.key.toLowerCase() === "a" && files?.length && view !== "trash") {
      e.preventDefault(); selected = new Set(files.filter(f => !f.deleted).map(itemKey));
    }
  }

  function toggle(f: Item, range: boolean, rows: Item[]) {
    const key = itemKey(f);
    const copy = new Set(selected);
    const start = rows.findIndex(item => itemKey(item) === last);
    if (range && start >= 0) {
      const i = rows.indexOf(f);
      for (const item of rows.slice(Math.min(i,start),Math.max(i,start) + 1)) copy.add(itemKey(item));
    } else {
      if (copy.has(key)) copy.delete(key);
      else copy.add(key);
      last = key;
    }
    selected = copy;
  }

  function open(file: Item) {
    if (!file.deleted && file.kind === "document") { show({kind:"document",file}); return; }
    if (file.deleted || (file.kind !== "folder" && file.kind !== "file")) { show({kind:"info",file}); return; }
    if (file.kind === "file") {
      if (ambiguousTemplate(file.name) && file.version && file.size!==null) {
        const at=loc, before=dialog, version=file.version, size=file.size;
        void perform("Opening "+file.name,async()=>{
          // Both suffixes also belong to source files. Browsers may guess
          // Word or PowerPoint from the suffix even when the bytes are text.
          const ref={...target(file),version};
          const prefix=size<8?new Uint8Array():new Uint8Array(await (
            await bridge.preview({...ref,range:[0,8]},false,new AbortController().signal)
          ).arrayBuffer());
          if(at!==loc || before!==dialog)return;
          const dot=/\.dot$/i.test(file.name);
          const media=isCompound(prefix)?dot?"application/msword":"application/vnd.ms-powerpoint"
            :dot?"text/vnd.graphviz":"text/x-gettext-translation-template";
          openFile({...file,media});
        });
      }else openFile(file);
      return;
    }
    const path = searching ? [] : loc.path;
    drive.go(searching ? "drive" : loc.view,[...path,{...target(file),name:file.name}]);
  }

  // A different tab can save between this tab's last listing and a click.
  // Follow text revisions without restarting a movie or switching mounts.
  function previewFile(opened:Item) {
    if (!canText(opened)) return opened;
    const current = files?.find(f => f.space === opened.space && f.id === opened.id);
    return current && current.mount === opened.mount && current.kind === "file" &&
      !current.deleted && current.name === opened.name && current.version && canText(current)
      ? current : opened;
  }

  function openFile(file:Item){
    if(supported(file))void office(w=>w.open(file));
    else show({kind:"preview",file});
  }

  async function perform(label: string, run: () => Promise<void>) {
    if (job) return;
    job = label; drive.error = "";
    try { await run(); }
    catch (err) { if (!(err instanceof Error && err.name === "AbortError")) report(err); }
    finally { job = ""; drive.changed(); }
  }

  // Capture the destination and filesystem entries during the gesture. Keep
  // local writes ordered, but let the user navigate, download or add another
  // selection without waiting for this one to finish.
  let batches = Promise.resolve();
  function transfer(batch: (skipped: string[]) => Promise<UploadFile[]>, update?: Item) {
    if (!canWrite && !update) return;
    const destination = here;
    const unread: string[] = [];
    const selection = batch(unread).then(files => ({files}), error => ({error}));
    if (!queued) {
      skipped = [];
      drive.error = "";
      drive.progress = {done:0,total:0};
    }
    localQueues++;
    gathering++;
    // Send each entire selection before waiting for the previous upload.
    // The shared worker owns the files if this tab closes mid-batch.
    batches = batches.then(async () => {
      const result = await selection;
      gathering--;
      void submit(result);
    });
    async function submit(result:Awaited<typeof selection>) {
      try {
        if ("error" in result) throw result.error;
        const batchFiles = result.files;
        if (unread.length) skipped = [...skipped,...unread];
        if (!batchFiles.length) {
          if (unread.length) return;
          throw new Error("Choose at least one file. Empty folders are skipped.");
        }
        const {errors,office:targets} = await bridge.call("uploadBatch",{
          destination,files:batchFiles,replace:update,
        });
        if (targets.length) void office(w=>w.queue(targets),true);
        if (errors.length) skipped = [...skipped,...errors];
        else success(update ? "New version saved locally" : batchFiles.length === 1 ? "File saved locally" : batchFiles.length + " files saved locally");
      } catch (err) {
        report(err);
      } finally {
        localQueues--;
        drive.changed();
      }
    }
  }
  function pick(input: HTMLInputElement, file?: Item) {
    const files = fromPicker(input.files);
    input.value = "";
    if (files.length) transfer(async () => files,file);
  }
  function save(items: Item[]) {
    const singleFile = items.length === 1 && (items[0].kind === "file" || items[0].kind === "document");
    void perform(singleFile ? items[0].name : "Preparing ZIP…",async () => {
      saving = true;
      const total=items.every(item=>item.kind==="file" && item.size!==null)
        ? items.reduce((sum,item)=>sum+item.size!,0) : 0;
      drive.downloadProgress = {done:0,total};
      try {
        if (singleFile) await download(bridge,items[0]);
        else await downloadZip(bridge,items,spaces,(count,done)=>{
          job=count+(count===1 ? " file in ZIP" : " files in ZIP");
          drive.downloadProgress={done,total};
        });
      } finally { saving=false; }
    });
  }
  async function saveFolder() {
    const folder = here;
    try {
      const entry = top ? rootSpace!.root! : await bridge.call("entry",{space:folder.space,node:folder.node});
      save([{...entry,space:folder.space}]);
    } catch (e) { drive.error = message(e); }
  }
  function mark(file: Item) {
    void perform("Updating star…",async () => {
      await bridge.call("star",{...reference(file),on:!file.starred});
      success(file.starred ? "Removed from Starred" : "Added to Starred");
    });
  }
  async function keepOffline(item: {space:string; node:string}, name:string, first:boolean) {
    if (offlineSaves.find(item)) return;
    drive.error = "";
    try {
      const result = await offlineSaves.save(item,name,first);
      cancelledCopy = !result;
      if (!result) return;
      if (result.skipped) success("Saved offline with skipped items. See Offline files for details.");
      else success(result.state === "ready" ? "Available offline in this browser" : "Updating offline copy…");
    } catch (err) { drive.error = message(err); }
    finally { drive.changed(); }
  }
  function cancelOffline(save: OfflineSave) {
    offlineSaves.cancel(save).catch(err => drive.error = message(err));
  }
  function removeOffline({space,node}: {space:string; node:string}) {
    void perform("Removing offline copy…",async () => {
      await bridge.call("pin",{space,node,on:false});
      success("Offline selection removed");
    });
  }
  function unpinDatabase({space,name,version}: OfflineDatabase) {
    void perform("Removing offline database…",async () => {
      await new DatabaseClient(bridge,space).send("unpin",{name,version});
      success("Offline copy removed. Your database stays in App data.");
    });
  }
  function restore(file: Item) {
    void perform("Restoring…",async () => {
      success(await restoreItem(bridge,file));
    });
  }
  function itemMenu(e: MouseEvent, file: Item) { menu = {at:anchor(e),kind:"file",file}; }
  // Dragged text and links are not uploads.
  const carriesFiles = (e: DragEvent) => !library && !!e.dataTransfer?.types.includes("Files");
  const canDrop = $derived(canWrite && !job && !dialog);
  function dragEnter(e: DragEvent) {
    if (!carriesFiles(e)) return;
    e.preventDefault(); drag++;
    if (canDrop) dropping = true;
  }
  function drop(e: DragEvent) {
    e.preventDefault();
    dropping = false; drag = 0;
    const data = e.dataTransfer;
    if (data && canDrop && carriesFiles(e)) transfer(skipped => fromDrop(data,skipped));
  }
</script>

<svelte:window onkeydown={key} onbeforeunload={e => {if (job || gathering || offlineSaves.items.length || ($tabs===1 && (queued || status?.pending))) warnBeforeLeaving(e);}}
  ondragenter={dragEnter} ondragleave={() => {drag = Math.max(0,drag - 1); if (!drag) dropping = false;}}
  ondragover={e => {e.preventDefault(); if (!library && e.dataTransfer) e.dataTransfer.dropEffect = canDrop && carriesFiles(e) ? "copy" : "none";}}
  ondrop={drop}/>

{#snippet fileOptions(f:Item)}
  {#if f.deleted}
    {#if canManage(f) && !f.hiddenByParent}
      <Option icon={RotateCcw} action={() => restore(f)} disabled={!!job}>Restore</Option>
      <Option icon={FilePenLine} action={() => show({kind:"rename",file:f})} disabled={!!job}>Restore as…</Option>
    {/if}
    {#if f.mount && canShare(f)}<Option icon={Share2} action={() => show({kind:"share",file:f})}>Manage access</Option>{/if}
    {#if canDiscard(f)}
      <hr/><Option icon={Trash2} danger action={()=>show({kind:"discard",files:[f],all:false,other:false})} disabled={!!job}>
        {f.mount?"Remove from trash":"Delete forever"}
      </Option>
    {/if}
    <Option icon={Info} action={() => show({kind:"info",file:f})}>Details</Option>
  {:else}
    {#if f.kind === "folder" || f.kind === "file" || f.kind === "document"}
      <Option icon={FolderOpen} action={() => open(f)}>Open</Option>
      <Option icon={Download} disabled={!!job} action={() => save([f])}>Download{f.kind === "folder" ? " ZIP" : ""}</Option>
      {#if canShare(f)}<Option icon={Share2} action={() => show({kind:"share",file:f})}>Share</Option>{/if}
      {#if f.kind === "folder" && canShare(f)}
        <Option icon={Bot} disabled={!!job} action={() => show({kind:"machines",file:f})}>Service access</Option>
      {/if}
    {/if}
    {#if canEdit(f) && f.kind === "file"}
      <Option icon={FileUp} disabled={!!job} action={() => {replacing = f; replace?.click();}}>Upload new version</Option>
    {/if}
    {#if !viewer && f.kind === "file"}
      <Option icon={History} action={() => show({kind:"versions",file:f})}>Version history</Option>
    {/if}
    {#if !viewer && !f.conflict && (f.version || f.documentRevision) && (f.kind==="file" || f.kind==="document")}
      <Option icon={Copy} disabled={!!job} action={() => show({kind:"copy",file:f})}>Make a copy</Option>
    {/if}
    {#if canManage(f)}
      <hr/>
      <Option icon={FilePenLine} action={() => show({kind:"rename",file:f})}>Rename</Option>
      <Option icon={FolderInput} action={() => show({kind:"move",files:[f]})}>Move</Option>
      <Option icon={f.starred ? StarOff : Star} disabled={!!job} action={() => mark(f)}>{f.starred ? "Remove star" : "Add star"}</Option>
    {/if}
    {#if !viewer && (f.kind === "file" || f.kind === "folder" || f.kind === "document")}
      {const ongoing = $derived(offlineSaves.find(target(f)))}
      {#if ongoing?.first}
        <Option icon={CircleX} disabled={ongoing.cancelled} action={() => cancelOffline(ongoing)}>Cancel offline copy</Option>
      {:else if f.pin?.direct}
        <Option icon={CircleMinus} disabled={!!job} action={() => removeOffline(target(f))}>Remove offline copy</Option>
      {:else if f.pin}
        <Option icon={CircleCheck} action={() => keepOffline(target(f),f.name,true)}>Keep offline separately</Option>
      {:else}
        <Option icon={HardDriveDownload} action={() => keepOffline(target(f),f.name,true)}>Make available offline</Option>
      {/if}
    {/if}
    <Option icon={Info} action={() => show({kind:"info",file:f})}>Details</Option>
    {#if canManage(f)}
      <hr/><Option icon={Trash2} danger disabled={!!job} action={() => show({kind:"trash",files:[f]})}>Move to trash</Option>
    {/if}
  {/if}
{/snippet}

{#if viewer && drive.linkError}
  <LinkUnavailable problem={drive.linkError} retry={() => drive.sync()} busy={drive.checking} offline={drive.linkOffline}/>
{:else}
  <div class={["app",{viewer,single}]}>
    {#if !viewer}<Sidebar {drive} profile={!compact.current || drive.drawer ? profile : undefined} createSpace={()=>show({kind:"createSpace"})} unlock={()=>show({kind:"unlock"})} apps={() => show({kind:"apps"})} devices={() => show({kind:"devices"})} sync={() => show({kind:"sync"})} views={() => show({kind:"views"})}/>{/if}
    <div class="workspace">
      <header class="topbar">
        {#if viewer}<Brand/>{:else}
          <IconButton class="mobile" label="Open navigation" onclick={() => drive.drawer = true}><Burger size={22}/></IconButton>
        {/if}
        {#if library}
          <div class="search">
            <Search size={19}/>
            <input type="search" bind:value={libraryFilter} bind:this={find} placeholder="Search this folder"
              aria-label="Search this folder" spellcheck="false" autocomplete="off"/>
            {#if libraryFilter}<IconButton label="Clear search" onclick={()=>libraryFilter=""}><X size={16}/></IconButton>{:else}<kbd>/</kbd>{/if}
          </div>
        {:else if !single}
          <div class="search">
            <Search size={19}/>
            <input type="search" bind:value={drive.query} bind:this={find} placeholder={viewer ? "Search this folder" : compact.current ? "Search Drive" : "Search files and folders"}
              aria-label="Search files and folders" spellcheck="false" autocomplete="off"/>
            {#if drive.query}<IconButton label="Clear search" onclick={() => drive.query = ""}><X size={16}/></IconButton>{:else}<kbd>/</kbd>{/if}
          </div>
        {/if}
        <div class="top-right">
          {#if library}
            <IconButton label="Refresh library" onclick={()=>drive.paused?onRenew():libraryView?.refresh()}>
              <RefreshCw size={17}/>
            </IconButton>
          {:else}
          {#if viewer}
            {#if !compact.current}<Privacy {profile}/>{/if}
          {:else}
            <button aria-label="Sync details" aria-describedby="sync-status" title={statusMessage}
              class={["sync-state",{red:needsAttention(status),offline:status?.online===false}]}
              onclick={() => show({kind:"sync"})}>
              {#if !status?.online || drive.paused}<CloudOff size={19}/>
              {:else if needsAttention(status)}<CircleAlert size={18}/>
              {:else if status?.pending || $transfers.preparing || $transfers.uploading || $transfers.downloading || $transfers.publishing || $transfers.checking}<Spinner size={17}/>{:else}<CloudCheck size={20}/>{/if}
              <span id="sync-status">{statusMessage}</span>
            </button>
          {/if}
          <IconButton label="Sync now" disabled={drive.checking} onclick={() => drive.paused ? onRenew() : drive.sync()}>
            <RefreshCw size={17} class={drive.checking ? "spin" : ""}/>
          </IconButton>
          {/if}
          {#if !viewer}
            <button aria-label={"Account menu for " + username} aria-haspopup="menu" class="user" onclick={e => menu = {kind:"user",at:anchor(e)}}>
              <span class="avatar">{username[0]?.toUpperCase()}</span><ChevronDown size={15}/>
            </button>
          {/if}
        </div>
      </header>
      <div class="scroller" bind:this={root}>
        <main class="drive-body">
          {#if $outdated}<Outdated tabs={$tabs} {link}/>{/if}
          {#if !link && status?.resetAt}
            <div class="notice error banner" role="alert">
              <span>Your account will reset on {date(status.resetAt, true)}. You’ll lose access to your files.</span>
              <button class="text-button" onclick={() => show({kind:"devices"})}>Review reset</button>
            </div>
          {/if}
          {#if library && loc.library}
            {#if drive.error}
              <div class="notice error banner" role="alert">
                <span>{drive.error}</span>
                <IconButton label="Dismiss error" onclick={() => drive.error = ""}><X size={16}/></IconButton>
              </div>
            {/if}
            {#key library.id}
              <ServerLibrary bind:this={libraryView} {bridge} {library} location={loc.library} query={libraryFilter}
                go={l=>drive.go("drive",[],l)} {success} paused={drive.paused} renew={onRenew} hold={drive.hold}
                office={(server,file)=>void office(w=>file?w.open(server.item(file),false,server):w.start(server.folder,"",server))}/>
            {/key}
          {:else}
          {#if !top && !searching && (!spaceRoot || loc.path.length > 1)}
            <div class="crumbs">
              {#if !spaceRoot}
                <button onclick={() => drive.go(loc.view)}>{viewer ? rootSpace?.root?.name || "Shared files" : titles[loc.view]}</button>
              {/if}
              {#each loc.path.slice(0,-1) as part,i}
                <span class="inline">{#if i || !spaceRoot}<ChevronRight size={14}/>{/if}<button onclick={() => drive.go(loc.view,loc.path.slice(0,i+1))}>{part.name}</button></span>
              {/each}
              <ChevronRight size={14}/>
            </div>
          {/if}
          <div class="title-row">
            <div class="heading"><h1>{title}</h1>
              {#if viewer || (view === "drive" && drive.current?.role === "reader")}<span class="view-only">View only</span>{/if}
              {#if compact.current}<Privacy {profile}/>{/if}
            </div>
            {#if canWrite}
              <div class="button-group">
                <Button icon={NotebookPen} class="new-document" disabled={!!job} onclick={() => show({kind:"newDocument",folder:here})}>New document</Button>
                <Button icon={PanelsTopLeft} class="new-office" disabled={!!job} onclick={()=>void office(w=>w.start(here))}>New Office file</Button>
                <Button icon={FolderPlus} disabled={!!job} onclick={() => show({kind:"folder",folder:here})}>New folder</Button>
                <div class="split">
                  <Button icon={Upload} class="primary" disabled={!!job} onclick={() => picker?.click()}>Upload</Button>
                  <IconButton label="More upload options" aria-haspopup="menu" disabled={!!job} onclick={e => menu = {kind:"upload",at:anchor(e)}}><ChevronDown size={15}/></IconButton>
                </div>
              </div>
            {/if}
            {#if view === "shared"}<Button icon={MailOpen} onclick={() => show({kind:"join"})}>Open invitation</Button>{/if}
            {#if view==="trash" && eligible.length}
              <Button icon={Trash2} disabled={!!job || drive.paused} onclick={()=>show({kind:"discard",files:eligible,all:true,other:otherTrash})}>Empty trash</Button>
            {/if}
            {#if viewer && !searching && rootSpace?.root}
              <Button icon={ArrowDownToLine} class="primary" disabled={!!job} onclick={saveFolder}>{rootSpace.root.kind === "folder" ? "Download folder" : "Download"}</Button>
            {/if}
          </div>
          {#if otherTrash}
            <p class="notice banner">Only owners can permanently delete items. Trash in another person’s drive will stay there.</p>
          {/if}
          {#if !viewer && view==="drive" && !searching && drive.current?.root && !drive.current.parent}
            {#key drive.current.id}
              <NativeFiles {bridge} space={drive.current} online={!drive.paused && status?.online!==false}
                pending={!!status?.pending} changed={act.changed}/>
            {/key}
          {/if}
          {#if view === "offline" && drive.offline}
            <OfflineSummary offline={drive.offline} {home} busy={!!job || drive.checking}
              canSave={!!rootSpace?.root} saving={item => !!offlineSaves.find(item)} save={keepOffline} remove={removeOffline} {spaces}
              openDatabase={database=>show({kind:"apps",database})} removeDatabase={unpinDatabase}/>
          {/if}
          {#if skipped.length}
            <div class="notice error banner" role="alert">
              <details class="skipped"><summary>{skipped.length} {skipped.length === 1 ? "file was" : "files were"} skipped</summary>
                {#each skipped as reason}<p><bdi>{reason}</bdi></p>{/each}
              </details>
              <IconButton label="Dismiss skipped files" onclick={() => skipped = []}><X size={16}/></IconButton>
            </div>
          {/if}
          {#if drive.error || drive.reading}
            <div class="notice error banner" role="alert">
              <span>{drive.error || drive.reading}</span>
              {#if drive.error}<IconButton label="Dismiss error" onclick={() => drive.error = ""}><X size={16}/></IconButton>
              {:else if syncSpace && status?.updateRequired.includes(here.space)}
                <Button class="small" onclick={() => show({kind:"sync"})}>Review update</Button>
              {:else}<Button class="small" onclick={() => drive.sync()}>Retry</Button>{/if}
            </div>
          {:else if drive.syncWarning}
            <div class="notice error banner" role="alert">
              <span>{drive.syncWarning}</span>
              <IconButton label="Dismiss error" onclick={() => drive.syncWarning = ""}><X size={16}/></IconButton>
            </div>
          {/if}
          {#if !viewer && !drive.reviewed && status?.blocked && syncSpace}
            <div class="notice banner" role="alert">
              <span>{status.blocked === 1 ? "One change needs review." : `${status.blocked} changes need review.`} Saved on this device.</span>
              <button class="text-button" onclick={() => show({kind:"sync"})}>Review changes</button>
            </div>
          {/if}
          {#if drive.linkOffline}
            <div class="notice banner"><span>Couldn’t refresh this link. Showing the last verified copy.</span>
              <button class="text-button" onclick={() => drive.sync()}>Retry</button></div>
          {/if}
          {#if drive.paused}
            <div class="notice banner"><span>Sync is paused. Changes stay on this device until you reconnect.</span>
              <button class="text-button" onclick={onRenew}>Reconnect</button></div>
          {/if}
          {#if drive.pairing}
            <div class="notice banner"><span>A device is waiting for your approval.</span>
              <button class="text-button" onclick={() => show({kind:"devices"})}>Review</button></div>
          {/if}
          {#if drive.invitation}
            <div class="notice banner"><span>Sharing has changed. Check the invitation or open Share on the item to confirm access.</span>
              <button class="text-button" onclick={() => {drive.invitation = false; drive.go("shared");}}>Review sharing</button>
              <IconButton label="Dismiss sharing update" onclick={() => drive.invitation = false}><X size={16}/></IconButton>
            </div>
          {/if}
          {#if searching && drive.documents.progress}
            <div class="search-progress">
              <span aria-live="polite">{drive.documents.progress}</span>
              {#if drive.documents.remaining}
                <button class="text-button" onclick={()=>drive.documents.more()}>Search more ({drive.documents.remaining} left)</button>
              {/if}
            </div>
          {/if}
          {#if picked.length}
            <div class="selection-bar">
              <IconButton label="Clear selection" onclick={() => selected = new Set()}><X size={18}/></IconButton>
              <strong class="grow">{picked.length} selected</strong>
              <IconButton label="Download selected" disabled={!!job} onclick={() => save(picked)}><Download size={18}/></IconButton>
              {#if allEditable && picked.every(f => f.space === picked[0].space)}
                <IconButton label="Move selected" disabled={!!job} onclick={() => show({kind:"move",files:picked})}><FolderInput size={18}/></IconButton>
              {/if}
              {#if allEditable}<IconButton label="Trash selected" disabled={!!job} onclick={() => show({kind:"trash",files:picked})}><Trash2 size={18}/></IconButton>{/if}
            </div>
          {:else if !single && (files?.length || adding)}
            <div class="tools-row">
              <span>{#if files?.length}{files.length} {files.length === 1 ? "item" : "items"}{adding ? " · " : ""}{/if}{adding ? "1 preparing" : ""}</span>
              <ViewControls {grid} setGrid={v => grid = v} order={sort} change={v => sort = v}/>
            </div>
          {/if}
          {#if !files}
            {#if !drive.reading}<div class="empty"><Spinner size={27}/></div>{/if}
          {:else if single && files[0]?.kind === "document"}
            <SharedDocument {bridge} file={files[0]}/>
          {:else if single && files[0]}
            <SharedFile {bridge} file={files[0]} {open}/>
          {:else if files.length || adding}
            <Library {grid} {bridge} {view} {spaces} {profile} order={sort} {files} {selected} {toggle} {open} menu={itemMenu}
              {adding} prepared={drive.progress.done}/>
          {:else if view!=="offline" || !drive.offline?.databases.length}
            <Empty {view} encrypted={rootSpace?.confidentiality==="e2ee"} first={top && view === "drive" && !viewer} canWrite={canWrite && !job} add={() => picker?.click()}
              samples={() => transfer(samples)} join={() => show({kind:"join"})}/>
          {/if}
          {/if}
        </main>
      </div>
    </div>
    {#if !viewer}
      <input bind:this={picker} hidden type="file" multiple aria-label="Select files to upload" onchange={e => pick(e.currentTarget)}/>
      <input bind:this={folders} hidden type="file" multiple aria-label="Select folder to upload" onchange={e => pick(e.currentTarget)}/>
      <input bind:this={replace} hidden type="file" aria-label="Select replacement" onchange={e => pick(e.currentTarget,replacing)}/>
    {/if}
    {#if menu}
      <Menu at={menu.at} close={() => menu = undefined}>
        {#if menu.kind === "file"}{@render fileOptions(menu.file)}
        {:else if menu.kind === "user"}
          <div class="menu-id">
            <strong><bdi>{username}</bdi></strong>
            {#if session.emailUnverified}
              <span class="unverified">Unverified email</span>
              <small>Verify your address in <bdi>{session.provider}</bdi> to receive email invitations.</small>
            {/if}
            <small>{short(account)}</small>
            {#if $tabs>1}<small>Signing out locks all {$tabs} tabs for this account.</small>{/if}
          </div>
          {#if canShareTabs()}
            <Option icon={UserRoundPlus} action={()=>{window.open("/?signin","_blank","noopener,noreferrer");}}>Use another account</Option>
          {/if}
          <Option icon={MonitorSmartphone} action={() => show({kind:"devices"})}>Devices</Option>
          <Option icon={PanelsTopLeft} action={()=>void office(w=>w.configure())}>Office settings</Option>
          <Option icon={Bot} action={() => show({kind:"machines"})}>Service accounts</Option>
          <Option icon={Cloud} action={() => show({kind:"sync"})}>Sync details</Option>
          <Option icon={SquareTerminal} disabled={!syncSpace?.root} action={() => show({kind:"developer"})}>Developer tools</Option><hr/>
          <Option icon={LogOut} disabled={!!job || !!queued} action={() => status?.pending ? show({kind:"leave"}) : onLock()}>Sign out</Option>
        {:else}
          <Option icon={FileUp} action={() => picker?.click()}>Upload files</Option>
          <Option icon={FolderUp} action={() => folders?.click()}>Upload folder</Option>
          <hr/><Option icon={FilePlus2} action={() => show({kind:"note",folder:here})}>New text file</Option>
          <Option icon={FileText} action={() => show({kind:"markdown",folder:here})}>New Markdown file</Option>
          <Option icon={NotebookPen} action={() => show({kind:"newDocument",folder:here})}>Collaborative document</Option>
          <Option icon={PanelsTopLeft} action={()=>void office(w=>w.start(here))}>New Office file</Option>
        {/if}
      </Menu>
    {/if}
    {#if dialog?.kind === "createSpace"}<SpaceDialog {...act} {drive} unlock={()=>show({kind:"unlock"})}/>
    {:else if dialog?.kind === "unlock"}<VaultSetup {...act}/>
    {:else if dialog?.kind === "devices"}<DeviceDialog {...act} {account} resetAt={status?.resetAt}/>
    {:else if dialog?.kind === "sync" && syncSpace}<SyncDialog {...act} {spaces} space={syncSpace} {status} paused={drive.paused} summary={statusMessage} traffic={$transfers}/>
    {:else if dialog?.kind === "apps" && appSpace}
      {#key appSpace.id}<AppData {...act} space={appSpace} selection={dialog.database} {status}/>{/key}
    {:else if dialog?.kind === "developer" && syncSpace}
      {#key syncSpace.id}<DeveloperDialog {...act} space={syncSpace}/>{/key}
    {:else if dialog?.kind === "views" && syncSpace}
      {#key syncSpace.id}<ViewsDialog {...act} space={syncSpace} {status} {open}/>{/key}
    {:else if dialog?.kind === "join"}<JoinDialog {...act} initial={dialog.initial} {account} unverifiedProvider={session.emailUnverified?session.provider:undefined}/>
    {:else if dialog?.kind === "leave"}
      <Modal title="Sign out before sync finishes?" onClose={close}>
        <p>Unsynced changes stay in this browser. Sign back in here to finish syncing. Clearing browser data can erase them.</p>
        <div class="modal-actions">
          <Button onclick={close}>Keep syncing</Button>
          <Button class="danger" onclick={onLock}>Sign out anyway</Button>
        </div>
      </Modal>
    {:else if dialog?.kind === "newDocument"}<NameDialog {...act} folder={dialog.folder} openDocument={open} openOffice={startOffice}/>
    {:else if dialog?.kind === "document"}
      <DocumentEditor {...act} file={dialog.file} {status} canEdit={canEdit(dialog.file)}
        writerCopy={viewer?undefined:copyDocument}
        share={canShare(dialog.file) ? () => {if (dialog?.kind === "document") show({kind:"share",file:dialog.file});} : undefined}/>
    {:else if dialog?.kind === "folder"}<NameDialog {...act} folder={dialog.folder}/>
    {:else if dialog?.kind === "note"}<Editor {...act} folder={dialog.folder} {home}/>
    {:else if dialog?.kind === "markdown"}<Editor {...act} folder={dialog.folder} {home} startName="Untitled.md"/>
    {:else if dialog?.kind === "rename"}<NameDialog {...act} folder={here} file={dialog.file}/>
    {:else if dialog?.kind === "move"}<MoveDialog {...act} files={dialog.files} {spaces} {home}/>
    {:else if dialog?.kind === "copy"}<MoveDialog {...act} files={[dialog.file]} {spaces} {home} copy/>
    {:else if dialog?.kind === "trash"}<TrashDialog {...act} files={dialog.files}/>
    {:else if dialog?.kind === "discard"}<EmptyTrashDialog {...act} files={dialog.files} all={dialog.all} other={dialog.other}/>
    {:else if dialog?.kind === "info"}<Details file={dialog.file} {spaces} {close}/>
    {:else if dialog?.kind === "share"}<ShareDialog {...act} file={dialog.file} plaintext={spaces.get(dialog.file.space)?.confidentiality === "plaintext"}/>
    {:else if dialog?.kind === "machines"}<MachineDialog {...act} file={dialog.file}/>
    {:else if dialog?.kind === "versions"}<VersionList {...act} file={dialog.file} canEdit={canEdit(dialog.file)}/>
    {:else if dialog?.kind === "preview"}
      {const file = $derived(previewFile(dialog.file))}
      <Preview {...act} folder={here} {home} {file} canEdit={canEdit(file)}
        share={canShare(file) ? () => show({kind:"share",file}) : undefined}
        history={viewer ? undefined : () => show({kind:"versions",file})}/>
    {/if}
    {#if Office}
      <Office bind:this={workspace} {spaces} {session} {status} {canEdit} {canShare}
        history={file=>show({kind:"versions",file})} share={file=>show({kind:"share",file})}
        change={save=>{if(save) drive.saved(save.before,save.file);act.changed();}} notify={success}/>
    {/if}
    {#if dropping}<div class="drag-overlay"><div><Upload size={36}/><h2>Drop to upload to {here.name}</h2></div></div>{/if}
    <TransferTray {job} saves={offlineSaves.items} cancelSave={cancelOffline} {uploadEncrypted} {privateTransfers} file={drive.staging.file} {queued} {saving} progress={drive.progress}
      download={drive.downloadProgress} {status} traffic={$transfers} paused={drive.paused}
      details={!viewer && syncSpace && !dialog ? () => show({kind:"sync"}) : undefined}/>
    {#if canNotify && toast}
      <div class="toast" role="status"><Check size={17}/>{toast.text}</div>
    {/if}
  </div>
{/if}
