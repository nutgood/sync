<script lang="ts">
  import { message } from "../bridge";
  import { readText } from "../preview.svelte";
  import Spinner from "../ui/Spinner.svelte";
  import TextView from "./TextView.svelte";
  import InlinePdf from "./InlinePdf.svelte";
  import CsvPreview from "../CsvPreview.svelte";
  import { picture } from "./packed";
  import { language } from "./text";
  import type { Archive, Member } from "./zip";

  let {archive,entry}:{archive:Archive;entry:Member}=$props();
  const name=$derived(entry.path);
  const media=$derived(picture(name));
  const pdf=$derived(/\.pdf$/i.test(name));
  const csv=$derived(/\.[ct]sv$/i.test(name));
  let failure=$state("");
  let src=$state("");
  let text=$state<string>();
  let blob=$state.raw<Blob>();
  $effect(()=>{
    const life=new AbortController();
    const type=media, isPdf=pdf;
    const path=name, file=archive;
    const max=type||isPdf?32*1024*1024:1024*1024;
    if(!isPdf && !type && !csv && !language({name:path})){
      failure="Download this entry to open it on your device.";
      return;
    }
    let url="";
    void file.extract(path,life.signal,max).then(async bytes=>{
      life.signal.throwIfAborted();
      if(type){
        url=URL.createObjectURL(bytes.slice(0,bytes.size,type));
        src=url;
      }else if(isPdf)blob=bytes;
      else{
        const value=await readText(bytes);
        if(!life.signal.aborted)text=value.body;
      }
    }).catch(e=>{if(!life.signal.aborted)failure=message(e);});
    return ()=>{life.abort();if(url)URL.revokeObjectURL(url);};
  });
</script>
<div class="attachment">
  {#if failure}
    <p role="status">{failure}</p>
  {:else if src}
    <img alt={name} {src} onerror={()=>failure="This image could not be displayed."}/>
  {:else if blob}
    <InlinePdf source={blob}/>
  {:else if text!==undefined}
    {#if csv}
      <CsvPreview {name} {text} delimiter={/\.tsv$/i.test(name)?"\t":","}/>
    {:else}
      <TextView file={{name,media:null}} {text}/>
    {/if}
  {:else}
    <Spinner/>
  {/if}
</div>
<style>
  .attachment{width:100%;height:100%;min-height:0;display:flex;align-items:center;justify-content:center;overflow:hidden}
  .attachment :global(.reader),.attachment :global(.csv-preview),.attachment img{max-height:100%;border:0;border-radius:0}
  p{text-align:center;padding:16px;color:var(--muted);font-size:14px}
</style>
