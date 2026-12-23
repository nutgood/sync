import zeta from "zetajs/zeta.js?raw";
import documentSource from "./document.js?raw";
import editor from "./editor.js?raw";

const js=(body:string)=>new Blob([body],{type:"text/javascript"});
export const scripts=()=>({
  "zeta.js":js(zeta),"document.js":js(documentSource),"editor.js":js(editor),
});
