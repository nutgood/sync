<script lang="ts">
  import { pageText } from "./basic";
  import type { Line, Page } from "./xml";
  import Sheet from "./Sheet.svelte";
  let {page,slide,changed}:{page:Page;slide:boolean;changed?:(line:Line,text:string)=>void}=$props();

  type Paragraph={line:Line;index:number};
  type TableRow={element:Element;cells:{element:Element;paragraphs:Paragraph[]}[]};
  type Block=Paragraph|{table:Element;rows:TableRow[]};
  const blocks=$derived.by(()=>{
    const parts:Block[]=[];
    page.lines.forEach((line,index)=>{
      const cell=line.tableCell;
      const row=cell?.parentElement;
      const table=row?.parentElement;
      if(!cell || !row || !table){parts.push({line,index});return;}
      let group=parts.at(-1);
      if(!group || !("table" in group) || group.table!==table){
        group={table,rows:[]};
        parts.push(group);
      }
      let tr=group.rows.at(-1);
      if(!tr || tr.element!==row){
        tr={element:row,cells:[]};
        group.rows.push(tr);
      }
      let td=tr.cells.at(-1);
      if(!td || td.element!==cell){
        td={element:cell,paragraphs:[]};
        tr.cells.push(td);
      }
      td.paragraphs.push({line,index});
    });
    return parts;
  });

  function fit(area:HTMLTextAreaElement){
    const resize=()=>{
      area.style.height="auto";
      area.style.height=(area.scrollHeight+2)+"px";
    };
    let width=0;
    const observer=new ResizeObserver(([rect])=>{
      if(width!==rect.contentRect.width){width=rect.contentRect.width;resize();}
    });
    observer.observe(area);
    area.addEventListener("input",resize);
    resize();
    return ()=>{observer.disconnect();area.removeEventListener("input",resize);};
  }
</script>

{#if page.rows}
  {#key page}<Sheet rows={page.rows} change={changed}/>{/key}
{:else}
  <article class={{slide,editing:!!changed}} aria-label={page.title}>
    {#snippet para({line,index:i}:Paragraph)}
      <div class={["line",line.role,{bold:line.bold,italic:line.italic}]}>
        {#if changed && line.write}
          <textarea {@attach fit} rows="1" aria-label={(slide?"Text ":"Paragraph ")+(i+1)} value={line.text}
            placeholder={line.role==="title"?"Title":line.role==="subtitle"?"Subtitle":line.role==="heading"?"Heading":"Type here…"}
            oninput={e=>changed?.(line,e.currentTarget.value)}></textarea>
        {:else}<span>{line.text || " "}</span>{/if}
      </div>
    {/snippet}
    {#each blocks as block (block)}
      {#if "table" in block}
        <div class="table"><table><tbody>
          {#each block.rows as row (row.element)}
            <tr>{#each row.cells as cell (cell.element)}
              <td>{#each cell.paragraphs as paragraph (paragraph.line)}
                {@render para(paragraph)}
              {/each}</td>
            {/each}</tr>
          {/each}
        </tbody></table></div>
      {:else}
        {@render para(block)}
      {/if}
    {:else}
      <p>This page has no text. Use the full layout to see drawings and images.</p>
    {/each}
    {#if !changed && page.lines.length && !pageText(page).trim()}<p>Blank page</p>{/if}
  </article>
{/if}

<style>
  article{box-sizing:border-box;background:white;padding:10% 11%;min-height:132cqw;color:#25354a;line-height:1.66;font-size:2.22cqw;overflow-wrap:anywhere}
  .line{margin-bottom:.65em;white-space:pre-wrap;min-height:1.5em}
  .title,.heading{color:#172f50;font-family:var(--title);font-weight:750;line-height:1.24;letter-spacing:-.025em;margin-top:.9em}
  .title{font-size:1.98em}
  .heading{font-size:1.35em}
  .line:first-child{margin-top:0}
  .title+.line:not(.heading){color:#506b94}
  .bold{font-weight:680}
  .italic{font-style:italic}
  .subtitle{color:#53677d;font-size:1.12em}
  article.slide{min-height:56.25cqw;display:flex;justify-content:center;flex-direction:column;padding:6% 9%;font-size:2.72cqw;line-height:1.38}
  .slide .title{font-size:1.96em;margin-bottom:.48em}
  .slide .title:before{content:"";display:block;height:.09em;width:1.2em;border-radius:8px;background:#3867cd;margin-bottom:.6em}
  article.editing .line{margin-bottom:.2em}
  article.editing textarea{box-sizing:border-box;display:block;font:inherit;line-height:inherit;color:inherit;letter-spacing:inherit;resize:none;overflow-y:hidden;min-height:1.55em;margin-left:-.3em;padding:.15em .3em;width:calc(100% + .6em);border:1px solid transparent;border-radius:.28em}
  article.editing textarea:hover{background:#f6f9ff}
  article.editing textarea:focus{background:#fff;border-color:#8daaf6;box-shadow:0 0 0 2px #3969d80d}
  .table{max-width:100%;overflow:auto;margin:1em 0}
  table{width:100%;border-spacing:0;border-collapse:collapse;line-height:1.36;font-size:.94em}
  td{min-width:5em;vertical-align:top;padding:.55em .62em;border:1px solid #dce3ee}
  tr:first-child{background:#edf3fd;color:#264274;font-weight:600}
  td .line:last-child{margin-bottom:0}
  td textarea{min-width:0;max-width:calc(100% + .6em)}
  article p{font-size:1em;color:var(--muted)}
  @media(max-width:660px){article{font-size:max(2.22cqw,14px);padding:8%}article.slide{font-size:max(2.72cqw,12px)}}
</style>
