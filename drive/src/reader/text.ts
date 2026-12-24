type FileName={name:string;media?:string|null};
const languages:Record<string,string>={
  ts:"TypeScript",tsx:"TSX",js:"JavaScript",mjs:"JavaScript",cjs:"JavaScript",jsx:"JSX",
  svelte:"Svelte",vue:"Vue",rs:"Rust",go:"Go",java:"Java",cs:"C#",fs:"F#",kt:"Kotlin",
  py:"Python",pyi:"Python",rb:"Ruby",php:"PHP",dart:"Dart",swift:"Swift",scala:"Scala",
  lua:"Lua",sh:"Shell",bash:"Bash",zsh:"Zsh",fish:"Fish",ps1:"PowerShell",pl:"Perl",
  c:"C",h:"C header",cpp:"C++",hpp:"C++ header",cc:"C++",cxx:"C++",zig:"Zig",
  json:"JSON",jsonl:"JSON Lines",ndjson:"JSON Lines",jsonc:"JSONC",sql:"SQL",graphql:"GraphQL",
  html:"HTML",htm:"HTML",xml:"XML",xhtml:"XHTML",svg:"SVG",xsl:"XSL",rss:"RSS",css:"CSS",scss:"SCSS",less:"Less",
  conf:"Config",cfg:"Config",env:"Environment",properties:"Properties",ini:"INI",yaml:"YAML",yml:"YAML",toml:"TOML",
  dockerfile:"Dockerfile",makefile:"Makefile",nix:"Nix",gradle:"Gradle",tex:"TeX",diff:"Diff",patch:"Patch",
  dot:"Graphviz",po:"Gettext",pot:"Gettext",md:"Markdown",mdown:"Markdown",markdown:"Markdown",mkd:"Markdown",
  rst:"reStructuredText",adoc:"AsciiDoc",txt:"Plain text",log:"Log",srt:"Subtitles",vtt:"WebVTT",
  gitignore:"Git ignore",editorconfig:"EditorConfig",readme:"Plain text",license:"Plain text",
};
const mediaTypes:Record<string,string>={
  "application/json":"JSON","text/markdown":"Markdown","text/x-markdown":"Markdown",
  "application/xml":"XML","application/javascript":"JavaScript","application/sql":"SQL",
  "image/svg+xml":"SVG","text/html":"HTML","application/xhtml+xml":"XHTML",
};
export function language(file:FileName){
  const suffix=file.name.split(".").pop()?.toLowerCase()??"";
  if(Object.hasOwn(languages,suffix))return languages[suffix];
  const media=file.media?.split(";")[0].trim().toLowerCase()??"";
  if(Object.hasOwn(mediaTypes,media)) return mediaTypes[media];
  if(media.endsWith("+json")) return "JSON";
  if(media.endsWith("+xml")) return "XML";
}
export function syntax(file:FileName) {
  const label=language(file);
  if(!label)return;
  return ["Plain text","Log","Markdown","AsciiDoc","reStructuredText","WebVTT","Subtitles"].includes(label)?"text":"code";
}

// Parse for validity only. Re-serializing a JS object would silently change
// large integers, duplicate keys, exponent notation and property order.
export function formattedJson(text:string):string|undefined {
  if(text.length>512*1024)return;
  try{JSON.parse(text);}catch{return;}
  const tokens=text.match(/"(?:[^"\\]|\\.)*"|[{}\[\],:]|[^\s{}\[\],:"]+/gu);
  if(!tokens || tokens.length>80_000)return;
  let result="",depth=0;
  const line=()=>"\n"+"  ".repeat(depth);
  for(let i=0;i<tokens.length;i++){
    const t=tokens[i];
    if(t==="{"||t==="["){
      result+=t;
      if(tokens[i+1]===(t==="{"?"}":"]")){result+=tokens[++i];continue;}
      if(++depth>64)return;
      result+=line();
    }else if(t==="}"||t==="]"){
      depth--;
      result+=line()+t;
    }else if(t===",")result+=","+line();
    else if(t===":")result+=": ";
    else result+=t;
    if(result.length>1024*1024)return;
  }
  return result;
}

export type Part={value:string;kind?:string;match?:number};
const keywords=new Set(("as async await break case catch class const continue def default do else enum export false finally fn for from function if impl import in interface let match mod mut new null private pub public return self static struct switch this throw true try type undefined use var while yield "+
  "SELECT FROM WHERE JOIN ORDER BY AS AND OR GROUP HAVING CREATE INSERT UPDATE DELETE VALUES").split(" "));

// Keep source as text nodes. Both token count and find results are bounded
// so a large file doesn't require a DOM element for each punctuation mark.
export function parts(text:string,code:boolean,query:string):{pieces:Part[];count:number;more:boolean}{
  const plain={pieces:[{value:text}],count:0,more:false};
  if(!query && (!code||text.length>180_000))return plain;
  const pattern=query
    ?new RegExp(query.replace(/[.*+?^{}$()|[\]\\]/g,"\\$&"),"giu")
    :/\/\/[^\n]*|#[^\n]*|"(?:[^"\\\n]|\\.)*"|'(?:[^'\\\n]|\\.)*'|\b(?:[A-Za-z_]\w*|0[xX][\da-fA-F]+|\d+(?:\.\d+)?(?:[eE][+-]?\d+)?)\b/g;
  const pieces:Part[]=[];
  let last=0,count=0,more=false;
  for(const item of text.matchAll(pattern)){
    const value=item[0];
    let kind:string;
    if(query){
      if(count===2500){more=true;break;}
      kind="match";
    }else if(value.startsWith("/")||value.startsWith("#"))kind="comment";
    else if(/^["']/.test(value))kind="string";
    else if(/^\d/.test(value))kind="number";
    else if(keywords.has(value))kind="keyword";
    else continue;
    if(item.index>last)pieces.push({value:text.slice(last,item.index)});
    pieces.push({value,kind,match:query?count++:undefined});
    last=item.index+value.length;
    if(pieces.length>6000)return plain;
  }
  if(last<text.length)pieces.push({value:text.slice(last)});
  return {pieces,count,more};
}
