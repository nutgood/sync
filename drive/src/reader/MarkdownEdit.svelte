<script lang="ts">
  import { tick } from "svelte";
  import { Bold, Code, Heading2, Italic, List, ListChecks, Quote } from "@lucide/svelte";
  import IconButton from "../ui/IconButton.svelte";
  import Markdown from "./Markdown.svelte";

  let {text=$bindable(),disabled=false}:{text:string;disabled?:boolean}=$props();
  let mode=$state<"write"|"split"|"preview">("write");
  let input=$state<HTMLTextAreaElement>();
  let preview=$state("");
  let compact=$state(false);
  let width=$state(0);
  const showEditor=$derived(mode!=="preview");
  const showReader=$derived(mode!=="write");

  $effect(()=>{
    compact=width<660;
    if(compact && mode==="split")mode="write";
  });
  $effect(()=>{
    if(!showReader)return;
    const value=text;
    const timer=setTimeout(()=>preview=value,180);
    return ()=>clearTimeout(timer);
  });
  async function switchTo(view:typeof mode) {
    mode=view;
    preview=text;
    await tick();
    input?.focus();
  }
  function format(left:string,right?:string) {
    if(disabled || !input)return;
    const start=input.selectionStart, end=input.selectionEnd;
    const multiline=right===undefined;
    const from=multiline && start>0 ? text.lastIndexOf("\n",start-1)+1 : start;
    const to=multiline && end>start && text[end-1]==="\n" ? end-1 : end;
    const body=text.slice(from,to);
    const replacement=multiline ? left+body.replaceAll("\n","\n"+left) : left+body+right;
    input.focus();
    input.setRangeText(replacement,from,to,"end");
    input.setSelectionRange(from+left.length,from+replacement.length-(right?.length??0));
    text=input.value;
  }
  function shortcut(e:KeyboardEvent){
    if(!(e.ctrlKey||e.metaKey)||e.altKey||e.shiftKey||e.isComposing)return;
    const name=e.key.toLowerCase();
    if(name==="b"||name==="i"){
      e.preventDefault();
      const tag=name==="b"?"**":"*";
      format(tag,tag);
    }
  }
</script>

<div class="writing" bind:clientWidth={width}>
  <div class="bar">
    {#if showEditor}
      <div class="tools">
        <IconButton label="Heading" {disabled} onclick={()=>format("## ")}><Heading2 size={17}/></IconButton>
        <IconButton label="Bold" {disabled} onclick={()=>format("**","**")}><Bold size={16}/></IconButton>
        <IconButton label="Italic" {disabled} onclick={()=>format("*","*")}><Italic size={16}/></IconButton>
        <IconButton label="Inline code" {disabled} onclick={()=>format("`","`")}><Code size={17}/></IconButton>
        <IconButton label="Quote" {disabled} onclick={()=>format("> ")}><Quote size={16}/></IconButton>
        <IconButton label="List" {disabled} onclick={()=>format("- ")}><List size={16}/></IconButton>
        <IconButton label="Checklist" {disabled} onclick={()=>format("- [ ] ")}><ListChecks size={17}/></IconButton>
      </div>
    {/if}
    <div class="modes">
      <button type="button" aria-pressed={mode==="write"} onclick={()=>switchTo("write")}>Write</button>
      {#if !compact}<button type="button" aria-pressed={mode==="split"} onclick={()=>switchTo("split")}>Split</button>{/if}
      <button type="button" aria-pressed={mode==="preview"} onclick={()=>switchTo("preview")}>Preview</button>
    </div>
  </div>
  <div class="pages">
    {#if showEditor}
      <textarea data-focus aria-label="Contents" bind:this={input} bind:value={text} {disabled}
        onkeydown={shortcut} autocapitalize="sentences" placeholder="Write in Markdown…"></textarea>
    {/if}
    {#if showReader}
      <div class="rendered"><Markdown text={preview}/></div>
    {/if}
  </div>
</div>
<style>
  .writing{border:1px solid var(--line);border-radius:12px;min-width:0;overflow:hidden}
  .bar,.tools,.modes,.pages{display:flex;align-items:center}
  .bar{gap:7px;padding:7px 9px;background:#f7f9fd;border-bottom:1px solid var(--line);flex-wrap:wrap}
  .tools{gap:2px;flex-wrap:wrap}
  .tools :global(.icon-button){width:31px;height:30px}
  .modes{margin-left:auto;background:#e8eef8;padding:3px;border-radius:9px}
  .modes button{background:none;color:var(--muted);padding:5px 11px;border-radius:6px;font-weight:600;font-size:13px}
  .modes button[aria-pressed=true]{color:var(--ink);background:white;box-shadow:0 1px 3px #25376418}
  .pages{height:clamp(180px,50dvh,680px);align-items:stretch;overflow:hidden}
  textarea,.rendered{width:0;flex:1;min-width:0;border-radius:0}
  textarea{height:100%;resize:none;padding:19px;border:0;font:14px/1.7 ui-monospace,monospace;tab-size:4}
  textarea:focus{box-shadow:inset 0 0 0 2px #9bbcf9;outline:0}
  .rendered{display:flex;flex-direction:column;overflow:auto}
  textarea+.rendered{border-left:1px solid var(--line)}
  @media(max-width:560px){textarea{font-size:16px;padding:14px}.pages{height:39dvh}}
</style>
