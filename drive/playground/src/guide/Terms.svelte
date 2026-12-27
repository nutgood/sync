<script lang="ts">
  import {tick} from "svelte";
  import {ArrowLeft, ArrowUpRight, BookOpen, BookOpenText, ChevronRight, Database, Search, X} from "@lucide/svelte";
  import {type Course,lessons} from "./course.svelte";
  import {terms,named,findTerms,type Definition} from "./terms";
  import {quantity} from "../model";
  import Source from "../Source.svelte";
  import type {Lab} from "../lab.svelte";

  let {course,lab,next}:{course?:Course;lab:Lab;next:(id:string)=>void}=$props();
  let dialog:HTMLDialogElement=$state()!;
  let field:HTMLInputElement=$state()!;
  let list:HTMLDivElement=$state()!;
  let article:HTMLDivElement=$state()!;
  let open=$state(false);
  let query=$state("");
  let only=$state(false);
  let index=$state(0);
  type Visit={query:string;only:boolean;index:number};
  let visits=$state<Visit[]>([]);
  let subject=$derived(course?.lesson.id);
  let specific=$derived(subject&&terms.some(t=>t.lesson===subject));
  let matches=$derived(findTerms(query,only?subject:undefined));
  let term=$derived(matches[index]??matches[0]);
  let lesson=$derived(lessons.find(l=>l.id===term?.lesson));
  let rows=$derived(term?.table&&lab.shown?.tables[term.table]?.rows);
  let related=$derived(term?.see?.map(n=>named.get(n)).filter((x):x is Definition=>!!x)??[]);
  let here=$derived(course&&course.lesson===lesson);

  function keyboard(event:KeyboardEvent){
    if(event.key!=="/"||event.ctrlKey||event.metaKey||event.altKey||document.querySelector("dialog[open]"))return;
    const target=event.target;
    if(target instanceof HTMLElement&&(target.isContentEditable||target.closest("input,textarea,select")))return;
    event.preventDefault();
    show();
  }
  async function reveal(){
    await tick();
    article?.scrollTo(0,0);
    list?.querySelector("button[aria-pressed=true]")?.scrollIntoView({block:"nearest"});
  }
  export async function show(name?:string){
    visits=[];
    query="";
    only=false;
    index=Math.max(0,terms.findIndex(t=>name?t.name===name:t.lesson===subject));
    open=true;
    await tick();
    dialog.showModal();
    if(!name&&matchMedia("(pointer:fine)").matches)field.focus();
    await reveal();
  }
  function select(i:number,focus=false){
    index=i;
    void reveal();
    if(focus)article?.focus({preventScroll:true});
  }
  function reset(q="",restrict=false){
    only=restrict;
    query=q;
    visits=[];
    select(0);
    list.scrollTop=0;
  }
  function follow(definition:Definition){
    visits=[...visits,{query,only,index}];
    query="";
    only=false;
    select(terms.indexOf(definition),true);
  }
  function back(){
    const prev=visits.pop();
    if(!prev)return;
    query=prev.query;
    only=prev.only;
    select(prev.index,true);
  }
  function searchKey(e:KeyboardEvent){
    if(e.key==="Enter")select(index,true);
    if(e.key!=="ArrowUp"&&e.key!=="ArrowDown")return;
    e.preventDefault();
    select(Math.max(0,Math.min(index+(e.key==="ArrowDown"?1:-1),matches.length-1)));
  }
  function view(table:string){
    dialog.close();
    if(course)void course.inspect({pane:"database",table});
    else{lab.inspect(table);lab.go("database")}
  }
</script>

<svelte:window onkeydown={keyboard} onhashchange={()=>dialog?.close()}/>
<button class="btn quiet terms" title="Find a Sync term (/)" aria-label="Sync terms" aria-keyshortcuts="/" onclick={()=>show()}><BookOpenText size={16}/><span>Sync terms</span></button>
{#if open}
  <dialog bind:this={dialog} aria-label="Sync terms" onclose={()=>open=false}>
    <div class="heading">
      <BookOpenText size={20}/>
      <h2>Sync terms</h2>
      <span>{terms.length} terms</span>
      <button aria-label="Close terms" class="icon" onclick={()=>dialog.close()}><X size={19}/></button>
    </div>
    <div class="find">
      <label>
        <Search size={17}/>
        <input aria-label="Find a term" placeholder="Search for a word, a key or a table" bind:this={field} value={query} oninput={e=>reset(e.currentTarget.value)} onkeydown={searchKey}/>
      </label>
      {#if query}
        <button class="icon" aria-label="Clear search" onclick={()=>{reset();field.focus()}}><X size={16}/></button>
      {:else if specific}
        <button class="btn restrict" aria-pressed={only} onclick={()=>reset("",!only)}>{only?"All terms":"This lesson"}</button>
      {/if}
    </div>
    <div class="library">
      <div class="matches" bind:this={list} role="group" aria-label="Matching terms">
        {#if query||only}<div class="count">{quantity(matches.length,"term")}</div>{/if}
        {#each matches as item,i (item.name)}
          {#if !query&&matches[i-1]?.group!==item.group}<div class="section">{item.group}</div>{/if}
          <button aria-pressed={item===term} onclick={()=>select(i,true)}>
            <span>{item.name}</span>
            {#if item===term}<ChevronRight size={14}/>{/if}
          </button>
        {/each}
      </div>
      <!-- svelte-ignore a11y_no_noninteractive_tabindex (Readers can move from the search box to the definition with Enter.) -->
      <div class="article" bind:this={article} role="region" aria-label="Definition" tabindex="0">
        {#if visits.length}
          <button class="text-btn back" onclick={back}><ArrowLeft size={14}/>Previous term</button>
        {/if}
        {#if term}
          <div class="eyebrow">{term.group}</div>
          <h2 aria-live="polite">{term.name}</h2>
          {#if term.also}<div class="aliases">{term.also}</div>{/if}
          <p>{term.example}</p>
          {#each term.detail.split("\n\n") as paragraph}<p>{paragraph}</p>{/each}
          <div class="actions">
            {#if lesson}
              <button onclick={()=>{dialog.close();if(!here)next(lesson!.id)}}>
                <BookOpen size={17}/><span>{here?"Back to":"Lesson ·"} {lesson.short}</span><ArrowUpRight size={14}/>
              </button>
            {/if}
            {#if term.table&&rows}
              <button onclick={()=>view(term.table!)}>
                <Database size={17}/><span><code>{term.table}</code> · {quantity(rows.length,"row")}</span><ArrowUpRight size={14}/>
              </button>
            {/if}
            {#if term.source}<Source topic={term.source} title={term.name}/>{/if}
          </div>
          {#if related.length}
            <h3>Related terms</h3>
            <div class="related">
              {#each related as item}<button onclick={()=>follow(item)}>{item.name}</button>{/each}
            </div>
          {/if}
        {:else}
          <h2>No match</h2>
          <p>Try the first few letters of a name. You can also look for a short name like FK.</p>
          <button class="btn" onclick={()=>{reset();field.focus()}}>Show all terms</button>
        {/if}
      </div>
    </div>
  </dialog>
{/if}

<style>
  dialog{width:min(845px,96vw);max-width:96vw;max-height:95dvh;height:min(670px,95dvh);padding:0;overflow:hidden}
  dialog[open]{display:flex;flex-direction:column}
  .heading,.find,.find label,.actions button,.matches button,.related{display:flex;align-items:center;gap:10px}
  .heading{padding:14px 17px 9px 23px;color:var(--primary)}
  .heading h2{font-size:16px;color:var(--ink)}
  .heading span,.count{color:var(--secondary);font-size:12px}
  .heading button{margin-left:auto}
  .find{padding:6px 22px 15px;border-bottom:1px solid var(--border)}
  .find label{flex:auto;min-width:0;border-radius:9px;padding:0 12px;color:var(--secondary);background:var(--dim);border:1px solid var(--border)}
  .find label:focus-within{border-color:var(--primary);box-shadow:0 0 0 3px var(--tint)}
  .find label input{width:100%;height:39px;padding:0;border:0;outline:0;box-shadow:none;background:transparent;font-size:14px}
  .find .restrict{font-size:12px;height:35px;padding:0 11px}
  .library{flex:1;min-height:0;display:grid;grid-template-columns:minmax(190px,31%) minmax(0,1fr)}
  .matches,.article{overflow:auto;overscroll-behavior:contain;scrollbar-width:thin}
  .matches{background:#fafbfe;border-right:1px solid var(--border);padding:8px 10px 20px}
  .matches button{justify-content:space-between;gap:4px;border-radius:7px;width:100%;text-align:left;font-size:13px;font-weight:480;padding:8px 11px;color:#424963}
  .matches button:hover{background:#eef1f6}
  .matches button[aria-pressed=true],.related button:hover{background:var(--tint);color:#5237ce;font-weight:610}
  .count,.section{font-size:12px;color:var(--secondary);padding:14px 10px 6px;font-weight:620}
  .article{padding:28px 32px 30px;outline-offset:-4px;overflow-wrap:anywhere}
  .article:focus-visible{outline:2px solid #cfc7ff}
  .eyebrow{font-size:12px;font-weight:600;color:#5a6390}
  .article h2{font-size:25px;letter-spacing:-.035em;line-height:1.2;margin:6px 0}
  .article p{font-size:15px;line-height:1.63;color:#303850;margin:15px 0}
  .article p+p{font-size:14px}
  .aliases{font:12.5px/1.6 var(--mono);color:var(--secondary)}
  .actions{border-block:1px solid var(--border);padding:10px 0;display:flex;align-items:flex-start;flex-direction:column;gap:2px}
  .actions button,.actions :global(.source){font-size:13px;line-height:1.5;min-height:32px;color:#533ac9;font-weight:550;gap:8px;text-align:left}
  .actions button:hover{text-decoration:underline}
  .article h3{margin:16px 0 10px;font-size:13px}
  .related{gap:7px;flex-wrap:wrap}
  .related button{font-size:12px;border:1px solid var(--border);border-radius:7px;padding:6px 10px;color:#363e5c}
  .back{margin-bottom:14px}
  @media(max-width:655px){
    .heading{padding:8px 10px 4px 15px}
    .find{padding:6px 13px 10px;gap:7px}
    .find label input{font-size:16px;height:36px}
    .find label input::placeholder{font-size:13px}
    .find label{gap:7px}
    .library{grid-template-columns:minmax(0,1fr);grid-template-rows:minmax(60px,22%) minmax(0,1fr)}
    .matches{border-right:0;border-bottom:1px solid var(--border);padding:3px 8px 8px}
    .matches button{padding:9px 7px}
    .count,.section{padding:5px 7px}
    .article{padding:17px 16px 24px}
    .article p,.article p+p{font-size:14px}
    .article h2{font-size:21px}
  }
</style>
