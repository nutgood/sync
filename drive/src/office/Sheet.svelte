<script lang="ts">
  import { letter } from "./sheets";
  import type { Cell, Row } from "./xml";
  let {rows, change}:{rows:Row[]; change?:(cell:Cell,s:string)=>void}=$props();
  const columns=$derived(Math.max(4,...rows.map(row=>(row.cells.at(-1)?.col??0)+1)));
  const cells=$derived(rows.map(row=>new Map(row.cells.map(c=>[c.col,c]))));
  // Size long sheets in batches so a distant formula does not produce
  // half a million empty DOM nodes in the lightweight editor.
  const size=$derived(Math.max(12,Math.min(100,Math.floor(3000/columns))));
  let offset=$state(0);
  let selection=$state("");
  let table:HTMLTableElement;
  let before="";
  let notice=$state<{label:string;text:string;error:boolean}>();
  // An ordinary input would drop line breaks from the value it is given.
  const lines=(text:string)=>Math.min(4,text.split("\n",4).length);
  function edit(cell:Cell,field:HTMLTextAreaElement,label:string){
    field.rows=lines(field.value);
    const {error,note}=cell.check?.(field.value)??{};
    notice=error||note?{label,text:(error??note)!,error:!!error}:undefined;
    field.setAttribute("aria-invalid",String(!!error));
    // Each keystroke is saved. Don't leave the start of a rejected value.
    if(!error) change?.(cell,field.value);
    else if(cell.text!==before) change?.(cell,before);
  }
  function move(e:KeyboardEvent & {currentTarget:HTMLTextAreaElement},row:number,col:number){
    if(e.isComposing || e.keyCode===229) return;
    const {value,selectionStart:from,selectionEnd:to}=e.currentTarget;
    let step=0;
    if(e.key==="Enter"){
      if(e.shiftKey) return;
      e.preventDefault();
      if(e.altKey){
        e.currentTarget.setRangeText("\n",from,to,"end");
        e.currentTarget.dispatchEvent(new InputEvent("input",{bubbles:true}));
        return;
      }
      step=1;
    // Arrows leave the cell from its first or last line.
    } else if(e.key==="ArrowUp" && !value.slice(0,from).includes("\n")) step=-1;
    else if(e.key==="ArrowDown" && !value.slice(to).includes("\n")) step=1;
    if(!step) return;
    const field=table.querySelector<HTMLTextAreaElement>('[data-cell="'+(row+step)+'-'+col+'"]');
    if(field){e.preventDefault();field.focus();field.select();}
  }
</script>

<section class="sheet">
  {#if change}
    <div class="note">
      <span>{selection || "Select a cell"}</span>
      {#if notice}
        <strong role="alert" class={{error:notice.error}}>{notice.label}{notice.error?" wasn’t changed":""}: {notice.text}</strong>
      {:else}
        <small>Shift + Enter adds a line. Formulas are read-only. Open the full editor to recalculate.</small>
      {/if}
    </div>
  {/if}
  <table bind:this={table} style:min-width={(columns*10+3.5)+"em"}>
    <thead><tr>
      <th aria-label="Row"></th>
      {#each Array(columns) as _,i}<th scope="col">{letter(i)}</th>{/each}
    </tr></thead>
    <tbody>
      {#each rows.slice(offset,offset+size) as row,r (row)}
        <tr>
          <th scope="row">{row.index}</th>
          {#each Array(columns) as _,i}
            {const c=$derived(cells[offset+r].get(i))}
            {const label=$derived(letter(i)+row.index)}
            <td class={{numeric:c?.numeric,formula:!!c?.formula}} title={c?.formula??c?.text}>
              {#if c && change && c.write}
                <textarea rows={lines(c.text)} value={c.text} aria-label={label} data-cell={r+"-"+i} maxlength="32767"
                  oninput={e=>edit(c,e.currentTarget,label)} onkeydown={e=>move(e,r,i)}
                  onfocus={()=>{selection=label;before=c.text;}}
                  onblur={e=>{e.currentTarget.value=c.text;e.currentTarget.rows=lines(c.text);e.currentTarget.removeAttribute("aria-invalid");}}></textarea>
              {:else}<span>{change && c?.formula ? c.formula : c?.text || c?.formula || ""}</span>{/if}
            </td>
          {/each}
        </tr>
      {/each}
    </tbody>
  </table>
  {#if rows.length>size}
    <footer>
      <button disabled={offset===0} onclick={()=>offset=Math.max(0,offset-size)}>Previous rows</button>
      {offset+1}–{Math.min(offset+size,rows.length)} of {rows.length}
      <button disabled={offset+size>=rows.length} onclick={()=>offset+=size}>Next rows</button>
    </footer>
  {/if}
</section>

<style>
  .sheet{width:100%;min-height:100%;background:white}
  table{table-layout:fixed;border-spacing:0;width:100%;font-size:1em;color:#193046;font-variant-numeric:tabular-nums}
  td,th{border:solid #dde6e8;border-width:0 1px 1px 0;min-width:10em;height:2.7em;padding:0;background:white}
  td{vertical-align:top}
  th{font-weight:550;background:#edf4f3;color:#44645f;text-align:center;font-size:.86em}
  thead th{position:sticky;top:0;z-index:2}
  th:first-child{position:sticky;left:0;z-index:1;min-width:3.5em;width:3.5em}
  thead th:first-child{z-index:3}
  .sheet td span,.sheet td textarea{box-sizing:border-box;min-width:0;display:block;padding:.55em .85em;height:100%;margin:0;font:inherit;color:inherit;background:transparent;border:0;border-radius:0;text-align:inherit;width:100%;max-width:38em;overflow:hidden;white-space:nowrap;text-overflow:ellipsis}
  .sheet td textarea{height:auto;line-height:1.6;white-space:pre;overflow-y:auto;resize:none}
  .sheet td textarea:focus{background:#fbfffe;box-shadow:inset 0 0 0 2px #0c8665}
  .sheet td textarea:global([aria-invalid="true"]):focus{box-shadow:inset 0 0 0 2px #b3261e}
  .note strong{font-size:.86em;font-weight:560;color:#7c500c}
  .note strong.error{color:#b3261e}
  td.numeric,td.formula{text-align:right}
  td.formula{font-weight:600;background:#edf8f2}
  tbody tr:first-child td{font-weight:650;color:#1b5946;background:#f3f9f6}
  .note,footer{position:sticky;left:0;display:flex;align-items:center;gap:20px;background:white;border-bottom:1px solid var(--line);padding:.8em 1em}
  .note span{min-width:7em;font-weight:600}
  small{color:var(--muted)}
  footer{justify-content:center;position:sticky;bottom:0}
  footer button{color:var(--blue);font-weight:600}
  @media(max-width:650px){
    .note,footer{gap:10px;padding:.7em .8em}
    .note span{min-width:0;flex:none}
    .note small{font-size:12px}
  }
</style>
