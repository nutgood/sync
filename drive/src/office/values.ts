// Interpret what someone types into a cell that already holds a number or
// a date. Quick edit never guesses: text in a numeric column is skipped by
// SUM without any warning, and separators differ between locales.
export type Verdict={error?:string;note?:string};
export type Typed=Verdict & {number?:string};
export type DateKind="date"|"time";
// How a cell shows its value, where that decides what typing into it means.
export type Format=DateKind|"text"|"unknown";

export const decimal=(s:string)=>/^-?(?:0|[1-9]\d*)(?:\.\d+)?$/.test(s) && s.replace(/[^0-9]/g,"").length<=15;
const asText="Saved as text. Formulas such as SUM skip this cell.";
const asDate="Saved as text. Formulas don’t read it as a date.";
const plain="Enter a plain number such as 1250 or 12.5. Use the full editor for other formats.";

// Percentages and exponents mean the same everywhere. Normalize them to
// the xsd:double that both file formats store.
function number(value:string){
  if(decimal(value)) return value;
  const match=value.replace("−","-").match(/^([+-]?(?:\d+\.?\d*|\.\d+))(?:e([+-]?\d{1,3}))?\s*(%?)$/i);
  if(!match) return;
  const [,digits,exponent="0",percent]=match;
  if(digits.replace(/\D/g,"").replace(/^0+/,"").length>15) return;
  const n=Number(digits+"e"+(Number(exponent)-(percent?2:0)));
  return Number.isFinite(n)?String(n):undefined;
}

const figures=(text:string)=>/\d/.test(text) && /^[\d\s.,'’:\/%()+\-−–$€£¥]+$/.test(text);
// The value stays text. Say so if it reads like a number or a date.
export function keptText(value:string):Typed {
  const text=value.trim();
  const grouped=/^[+\-−]?\d{1,3}(?:[.,'’\s]\d{3})+(?:[.,]\d+)?$/.test(text);
  if(grouped || number(text)!==undefined || /^\d{16,}$/.test(text)) return {note:asText};
  return typedDate(text,"date",false).number!==undefined ? {note:asDate} : {};
}

// A placeholder such as n/a gives way to a number or a date, as an empty
// cell does. Digits already stored as text, such as an ID, stay text.
export function typedText(value:string,old:string,format?:Format,from1904=false):Typed {
  if(format==="text") return {};
  if(format==="unknown" || figures(old)) return keptText(value);
  if(!format) return typedNumber(value,false);
  if(!old || figures(value)) return typedDate(value,format,from1904);
  return /\d/.test(value) ? {note:asDate} : {};
}

export function typedNumber(value:string,numeric:boolean):Typed {
  const text=value.trim();
  if(!numeric){
    // An empty cell also takes phone numbers, dates and codes as text.
    return decimal(value) ? {number:value} : keptText(value);
  }
  if(!text) return value?{note:asText}:{};
  const n=number(text);
  if(n!==undefined) return {number:n};
  if(/^\d{16,}$/.test(text)) return {note:asText};
  return figures(text) ? {error:plain} : {note:asText};
}

// Built-in formats, then the tokens of a custom one. Elapsed times such as
// [h]:mm are totals, not a time of day, and stay plain numbers.
export function dateKind(id:number,code=""):DateKind|undefined {
  if((id>=14 && id<=17) || id===22 || (id>=27 && id<=31) || id===36 || (id>=50 && id<=58)) return "date";
  if((id>=18 && id<=21) || (id>=32 && id<=35) || id===45 || id===47) return "time";
  if(id<164 || /\[(?:h+|m+|s+)\]/i.test(code)) return;
  const tokens=code.replace(/"[^"]*"|\\.|[_*].|\[[^\]]*\]/g,"").split(";")[0].replace(/am\/pm|a\/p|general/gi,"");
  if(/[yd]/i.test(tokens)) return "date";
  if(/[hs]/i.test(tokens)) return "time";
  return /m/i.test(tokens) ? "date" : undefined;
}

const day=86_400;
const pad=(n:number)=>String(n).padStart(2,"0");
const clock=(s:number)=>pad(Math.floor(s/3600))+":"+pad(Math.floor(s/60)%60)+(s%60?":"+pad(s%60):"");
// Day 60 is a 29 February 1900 that never existed. Leave the earlier
// serials as numbers instead of displaying a wrong date.
const origin=(from1904:boolean)=>from1904?Date.UTC(1904,0,1):Date.UTC(1899,11,30);
const earliest=(from1904:boolean)=>from1904?0:61;
const latest=(from1904:boolean)=>from1904?2_957_003:2_958_465;

export function showDate(raw:string,kind:DateKind,from1904:boolean){
  const serial=raw.trim()?Number(raw):NaN;
  if(!Number.isFinite(serial) || serial<0) return;
  let whole=Math.floor(serial);
  let seconds=Math.round((serial-whole)*day);
  if(seconds===day){whole++;seconds=0;}
  if(kind==="time" && !whole) return clock(seconds);
  if(whole<earliest(from1904) || whole>latest(from1904)) return;
  const date=new Date(origin(from1904)+whole*day*1000).toISOString().slice(0,10);
  return seconds || kind==="time" ? date+" "+clock(seconds) : date;
}

export function typedDate(value:string,kind:DateKind,from1904:boolean):Typed {
  const text=value.trim();
  if(!/\d/.test(text)) return value?{note:asText}:{};
  const example=kind==="time"?"a time as HH:MM":"a date as YYYY-MM-DD";
  const match=text.match(/^(?:(\d{4})-(\d{1,2})-(\d{1,2}))?(?:(?:^|[ T]+)(\d{1,2}):(\d{2})(?::(\d{2}))?)?$/);
  if(!match) return {error:"Enter "+example+"."};
  const [,y,m,d,h="0",min="0",s="0"]=match;
  if(Number(h)>23 || Number(min)>59 || Number(s)>59) return {error:"Enter "+example+"."};
  let whole=0;
  if(y){
    const time=Date.UTC(Number(y),Number(m)-1,Number(d));
    const date=new Date(time);
    if(date.getUTCFullYear()!==Number(y) || date.getUTCMonth()!==Number(m)-1 || date.getUTCDate()!==Number(d))
      return {error:"That date doesn’t exist."};
    whole=(time-origin(from1904))/day/1000;
    if(whole<earliest(from1904)) return {error:"Use the full editor for dates before "+(from1904?"1904":"March 1900")+"."};
  } else if(kind==="date") return {error:"Enter "+example+"."};
  return {number:String(whole+(Number(h)*3600+Number(min)*60+Number(s))/day)};
}
