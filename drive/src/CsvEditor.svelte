<script lang="ts">
  import { tick } from "svelte";
  import { ChevronLeft, ChevronRight, Plus, Trash2, Undo2 } from "@lucide/svelte";
  import { columnName, editSheet, limits, type Sheet } from "./csv";
  import Button from "./ui/Button.svelte";
  import IconButton from "./ui/IconButton.svelte";

  let {sheet, text, change, disabled}:{
    sheet:Sheet; text:string; change:(next:string)=>void; disabled:boolean;
  }=$props();
  let scroll:HTMLDivElement;
  let row=$state(0), column=$state(0);
  let previous=$state.raw<string[]>([]);
  let editing="";
  const count=$derived(sheet.rows.length);
  const step=$derived(Math.min(40,Math.floor(640/sheet.columns)));
  const start=$derived(Math.floor(Math.min(row,count-1)/step)*step);
  const col=$derived(Math.min(column,sheet.columns-1));
  const line=$derived(Math.min(row,count-1));
  const address=$derived(columnName(col)+(line+1));

  async function focus(r:number,c:number){
    row=Math.max(0,Math.min(count-1,r));
    column=Math.max(0,Math.min(sheet.columns-1,c));
    await tick();
    const cell=scroll?.querySelector<HTMLTextAreaElement>('[data-cell="'+address+'"]');
    cell?.focus();
    cell?.select();
  }

  async function apply(op:Parameters<typeof editSheet>[1]){
    if(disabled) return;
    const key=op.kind==="cell"?op.row+"-"+op.column:"";
    if(!key || editing!==key) previous=[...previous.slice(-9),text];
    editing=key;
    const next=editSheet(sheet,op);
    change(next);
    if(key) return;
    await tick();
    await focus(op.kind==="appendRow"?count-1:row,op.kind==="appendColumn"?sheet.columns-1:col);
  }
  async function undo(){
    if(!previous.length || disabled) return;
    editing="";
    change(previous.at(-1)!);
    previous=previous.slice(0,-1);
    await tick();
    await focus(line,col);
  }
  function move(e:KeyboardEvent){
    if(e.isComposing || e.keyCode===229 || e.ctrlKey || e.altKey || e.metaKey) return;
    if(e.key==="Enter" && !e.shiftKey){
      e.preventDefault();
      if(line<count-1) void focus(line+1,col);
    } else if(e.key==="Tab"){
      const index=line*sheet.columns+col+(e.shiftKey?-1:1);
      if(index<0 || index>=count*sheet.columns) return;
      e.preventDefault();
      void focus(Math.floor(index/sheet.columns),index%sheet.columns);
    }
  }
</script>

<div class="sheet">
  <div class="tools">
    <strong>{address}</strong>
    <Button class="small" icon={Plus} disabled={disabled || count>=limits.rows || (count+1)*sheet.columns>limits.cells}
      onclick={()=>apply({kind:"appendRow"})}>Add row</Button>
    <Button class="small" icon={Plus} disabled={disabled || sheet.columns>=limits.columns || (sheet.columns+1)*count>limits.cells}
      onclick={()=>apply({kind:"appendColumn"})}>Add column</Button>
    <IconButton label="Undo change" disabled={disabled || !previous.length} onclick={undo}><Undo2 size={16}/></IconButton>
    <span class="grow"></span>
    <Button class="small" icon={Trash2} disabled={disabled || count<2} onclick={()=>apply({kind:"removeRow",index:line})}>Delete row {line+1}</Button>
    <Button class="small" icon={Trash2} disabled={disabled || sheet.columns<2} onclick={()=>apply({kind:"removeColumn",index:col})}>Delete column {columnName(col)}</Button>
  </div>
  <div class="scroll" bind:this={scroll}>
    <table aria-label="Edit table">
      <thead><tr><th aria-label="Row"></th>
        {#each Array(sheet.columns) as _,c}
          <th scope="col" class={{active:c===col}}>{columnName(c)}</th>
        {/each}
      </tr></thead>
      <tbody>
        {#each sheet.rows.slice(start,start+step) as values,i}
          {const r=$derived(start+i)}
          <tr class={{first:r===0}}>
            <th scope="row" class={{active:r===line}}>{r+1}</th>
            {#each Array(sheet.columns) as _,c}
              {const value=$derived(values[c]??"")}
              {const id=$derived(columnName(c)+(r+1))}
              <td>
                <textarea {disabled} aria-label={"Cell "+id} data-cell={id} spellcheck="false"
                  rows={Math.min(4,value.split("\n",4).length)} {value}
                  onfocus={()=>{row=r;column=c;}} onkeydown={move}
                  oninput={e=>apply({kind:"cell",row:r,column:c,value:e.currentTarget.value})}></textarea>
              </td>
            {/each}
          </tr>
        {/each}
      </tbody>
    </table>
  </div>
  <div class="foot">
    <span>Enter moves down · Shift + Enter adds a line</span>
    <div>Rows {start+1}–{Math.min(start+step,count)} of {count.toLocaleString()}
      {#if count>step}
        <IconButton label="Previous rows" disabled={!start||disabled} onclick={()=>focus(start-step,col)}><ChevronLeft size={15}/></IconButton>
        <IconButton label="Next rows" disabled={start+step>=count||disabled} onclick={()=>focus(start+step,col)}><ChevronRight size={15}/></IconButton>
      {/if}
    </div>
  </div>
</div>

<style>
  .sheet{border-radius:12px;border:1px solid var(--line);overflow:hidden;min-width:0}
  .scroll{max-height:42dvh;overflow:auto}
  .tools,.foot,.foot div {display:flex;align-items:center;gap:5px;flex-wrap:wrap}
  .tools,.foot{padding:9px 12px}
  .grow{flex:1}
  strong{font-variant-numeric:tabular-nums;min-width:44px;color:var(--blue)}
  .foot{font-size:12px;color:var(--muted);justify-content:space-between}
  table{width:100%;border-spacing:0;border-collapse:separate}
  th,td{padding:0;border-bottom:1px solid var(--line);border-right:1px solid var(--line);vertical-align:top}
  th{font-size:12px;color:var(--muted);font-weight:550;position:sticky;background:#f6f8fc;padding:6px 10px;z-index:1}
  tbody th{left:0;min-width:36px;width:38px;vertical-align:middle}
  thead th{top:0;z-index:2;border-top:1px solid var(--line)}
  th.active{background:#e2eaff;color:#1d50c6}
  td{min-width:152px}
  td textarea{display:block;font-size:14px;line-height:22px;resize:none;border-radius:0;border:0;padding:7px 11px;transition:none;color:var(--ink)}
  td textarea:focus{box-shadow:inset 0 0 0 2px var(--blue)}
  .first textarea{font-weight:620;background:#effaf6;color:#155849}
  @media(max-width:600px){
    .tools,.foot{padding:6px}
    .scroll{max-height:34dvh}
    .grow,.foot>span{display:none}
    td{min-width:112px}
    strong{min-width:28px}
  }
</style>
