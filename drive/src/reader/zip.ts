import { previewRange } from "../preview-range";
import { assetError } from "../release";

export type ReadRange=(start:number,end:number,signal:AbortSignal)=>Promise<Blob>;
export type Member={
  path:string; size:number; packed:number; offset:number; flags:number;
  method:number; crc:number; folder:boolean;
};
const corrupt="Drive can’t read this archive. Download the original to open it locally.";
const limit="This archive is too large to browse. Download the original to open it locally.";
const split="Open this multi-part archive with a desktop app.";
const decoder=new TextDecoder("utf-8",{fatal:true,ignoreBOM:true});
const maxBlock=4*1024*1024;
export const maxMember=64*1024*1024;
const sentinel=0xffffffff;

function check(ok:unknown,error=corrupt):asserts ok {
  if(!ok)throw Error(error);
}
class Fields {
  private view:DataView;
  constructor(buffer:ArrayBufferLike,offset=0,length=buffer.byteLength-offset){
    this.view=new DataView(buffer,offset,length);
  }
  short(i:number){return this.view.getUint16(i,true);}
  word(i:number){return this.view.getUint32(i,true);}
  long(i:number){
    const n=Number(this.view.getBigUint64(i,true));
    check(Number.isSafeInteger(n),limit);
    return n;
  }
  name(i:number,length:number){
    try{
      return decoder.decode(new Uint8Array(this.view.buffer,this.view.byteOffset+i,length));
    }catch{throw Error("Drive can only display archives with UTF-8 file names.");}
  }
}

function directory(bytes:Uint8Array,count:number,offset:number){
  const data=new Fields(bytes.buffer,bytes.byteOffset,bytes.length);
  const members=new Map<string,Member>();
  let pos=0;
  for(let i=0;i<count;i++){
    check(pos+46<=bytes.length && data.word(pos)===0x02014b50);
    const flags=data.short(pos+8), method=data.short(pos+10);
    const crc=data.word(pos+16);
    let packed=data.word(pos+20), size=data.word(pos+24), local=data.word(pos+42);
    const length=data.short(pos+28), extra=data.short(pos+30);
    check(data.short(pos+34)===0,split);
    const name=pos+46, end=name+length+extra;
    pos=end+data.short(pos+32);
    check(length>0 && length<=2048 && pos<=bytes.length);
    const path=data.name(name,length);
    const folder=path.endsWith("/");
    const parts=(folder?path.slice(0,-1):path).split("/");
    // Members are only addressed by their exact names, never as OS paths.
    check(!/[\0-\x1f\\\x7f\u202a-\u202e\u2066-\u2069]/.test(path)
      && !parts.some(p=>!p || p==="." || p==="..") && !members.has(path));
    if(size===sentinel || packed===sentinel || local===sentinel){
      let found=false;
      for(let p=name+length;p+4<=end;){
        const tag=data.short(p), next=p+4+data.short(p+2);
        check(next<=end);
        if(tag===1){
          let field=p+4;
          const take=()=>{field+=8;check(field<=next);return data.long(field-8);};
          if(size===sentinel)size=take();
          if(packed===sentinel)packed=take();
          if(local===sentinel)local=take();
          found=true;
          break;
        }
        p=next;
      }
      check(found);
    }
    check(local+30+length+packed<=offset);
    members.set(path,{path,size,packed,offset:local,flags,method,crc,folder});
  }
  check(pos===bytes.length);
  return members;
}

export function unavailable(entry:Member,max=maxMember) {
  if(entry.flags&0x2041)return "This entry requires an archive password.";
  if(entry.method!==0 && entry.method!==8)return "This compression method needs a desktop app.";
  if(entry.size>max || entry.packed>max+1024*1024)return "This entry is too large to open here.";
}

const unverified="This entry could not be verified.";
function unpack(entry:Member,bytes:Uint8Array<ArrayBuffer>,signal:AbortSignal):Promise<Blob>{
  return new Promise((resolve,reject)=>{
    signal.throwIfAborted();
    const worker=new Worker(new URL("./unpack.worker.ts",import.meta.url),{type:"module"});
    function finish(result?:unknown){
      clearTimeout(timeout);
      signal.removeEventListener("abort",cancel);
      worker.terminate();
      if(result instanceof Blob)resolve(result);
      else reject(signal.aborted?signal.reason:result instanceof Error?result:Error(unverified));
    }
    const timeout=setTimeout(()=>finish(),10_000);
    const cancel=()=>finish();
    signal.addEventListener("abort",cancel,{once:true});
    worker.onerror=()=>void assetError(Error(unverified)).then(finish);
    worker.onmessage=e=>finish(e.data);
    worker.postMessage({entry,bytes},[bytes.buffer]);
  });
}

// Read the ZIP directory once. Reads are pinned to one Drive version. Retain
// its suffix for small books and entries stored next to the directory.
export async function openArchive(size:number,read:ReadRange,signal:AbortSignal){
  check(Number.isSafeInteger(size) && size>=22);
  let tailStart=size;
  let tail=new Uint8Array(0);
  async function get(start:number,end:number,life=signal,out?:Uint8Array<ArrayBuffer>){
    life.throwIfAborted();
    check(0<=start && start<=end && end<=size);
    const bytes=out??new Uint8Array(end-start);
    // A long directory, comment or member may straddle the cached suffix.
    if(end>tailStart){
      const from=Math.max(start,tailStart);
      bytes.set(tail.subarray(from-tailStart,end-tailStart),from-start);
      end=from;
    }
    for(let i=start;i<end;){
      const n=Math.min(end,i+maxBlock);
      const part=await previewRange(()=>read(i,n,life),n-i,life);
      bytes.set(new Uint8Array(await part.arrayBuffer()),i-start);
      i=n;
    }
    life.throwIfAborted();
    return bytes;
  }
  async function readEnd(length:number){
    const start=Math.max(0,size-length);
    tail=await get(start,size);
    tailStart=start;
    const end=new Fields(tail.buffer);
    let at=tail.length-22;
    while(at>=0 && (end.word(at)!==0x06054b50 || at+22+end.short(at+20)!==tail.length))at--;
    return {end,at};
  }
  // The usual directory fits in a short read, even if we have to retry it.
  // Allow for a 65,535-byte comment, the end record and ZIP64 records.
  const maxTail=0xffff+22+20+56;
  let {end,at}=await readEnd(size<=maxTail?size:16*1024);
  // Look for a ZIP64 locator in the 20 bytes before the end record too.
  if(at<20 && tailStart>0)({end,at}=await readEnd(maxTail));
  check(at>=0);
  check(!end.word(at+4) && end.short(at+8)===end.short(at+10),split);
  let count=end.short(at+10), length=end.word(at+12), start=end.word(at+16), stop=at+tailStart;
  if(count===65535 || length===sentinel || start===sentinel ||
    (at>=20 && end.word(at-20)===0x07064b50)){
    check(at>=20 && end.word(at-20)===0x07064b50);
    check(!end.word(at-16) && end.word(at-4)===1,split);
    stop=end.long(at-12);
    const big=new Fields((await get(stop,stop+56)).buffer);
    check(big.word(0)===0x06064b50 && big.long(4)>=44 && stop+12+big.long(4)===tailStart+at-20);
    check(!big.long(16) && big.long(24)===big.long(32),split);
    count=big.long(32);
    length=big.long(40);
    start=big.long(48);
  }
  check(count<=10_000 && length<=maxBlock,limit);
  check(start+length===stop);
  const members=directory(await get(start,stop),count,start);

  async function extract(path:string,life:AbortSignal,max=maxMember){
    const entry=members.get(path);
    check(entry && !entry.folder);
    const error=unavailable(entry,Math.min(max,maxMember));
    if(error)throw Error(error);
    const {offset,method,packed}=entry;
    check(method!==0 || packed===entry.size);
    // A single small read often includes both header and compressed data.
    const head=await get(offset,Math.min(start,offset+Math.min(64*1024,30+2048+packed)),life);
    const local=new Fields(head.buffer);
    check(local.word(0)===0x04034b50 && local.short(6)===entry.flags && local.short(8)===method);
    const length=local.short(26), skip=30+length+local.short(28);
    check(30+length<=head.length && local.name(30,length)===path && offset+skip+packed<=start);
    const bytes=new Uint8Array(packed);
    const prefix=head.subarray(skip,skip+packed);
    bytes.set(prefix);
    if(prefix.length<packed)await get(offset+skip+prefix.length,offset+skip+packed,life,bytes.subarray(prefix.length));
    return unpack(entry,bytes,life);
  }
  return {members,extract};
}
export type Archive=Awaited<ReturnType<typeof openArchive>>;
