<script lang="ts">
  import type {RichText,RichDoc} from "./model";
  let {content,peer,peerLabel=""}:{content:RichText;peer?:RichDoc["peers"][number];peerLabel?:string}=$props();
  let focus=$derived(peer?.focus??-1);
  let anchor=$derived(peer?.anchor??-1);
  // The document engine uses Unicode scalar offsets. Split only at style
  // boundaries and selection endpoints, including a caret at the very end.
  let pieces=$derived.by(()=>{
    const pieces:{at:number;text:string;styles:string[];highlight:boolean}[]=[];
    const start=Math.min(focus,anchor),end=Math.max(focus,anchor);
    let pos=0;
    for(const run of content.runs){
      const chars=Array.from(run.text);
      const last=pos+chars.length;
      const points=[pos,...new Set([start,end].filter(k=>k>pos&&k<last)),last];
      for(let i=1;i<points.length;i++){
        const at=points[i-1];
        pieces.push({at,styles:run.styles,highlight:at>=start&&at<end,text:chars.slice(at-pos,points[i]-pos).join("")});
      }
      pos=last;
    }
    pieces.push({at:pos,text:"",styles:[],highlight:false});
    return pieces;
  });
</script>
<div class="content" aria-label="Document preview">{#each pieces as piece}{#if piece.at===focus}<i class="caret" aria-label={peerLabel+" cursor"}></i>{/if}<span class={[piece.styles,{range:piece.highlight}]}>{piece.text}</span>{/each}</div>
<style>
  .content{overflow-wrap:anywhere;white-space:pre-wrap;font-size:16px;line-height:1.6;color:#27314d;max-height:180px;overflow:auto;min-height:26px}
  .bold{font-weight:700}.italic{font-style:italic}.underline{text-decoration:underline}
  .highlight{background:#fdf0aa}.code{font-family:var(--mono);font-size:14px;padding:1px 3px;background:#ececf6;border-radius:4px}
  .range{background:#d3eafb;color:#185c9f}
  .caret{display:inline-block;position:relative;height:1.1em;width:0;vertical-align:-.2em;border-left:2px solid #137ad8}
  .caret:before{content:"";height:5px;width:5px;border-radius:50%;background:#137ad8;position:absolute;top:-1px;left:-3.5px}
</style>
