import type {Operation} from "./security";
import {brief} from "./model";
export type Span={id:string;title:string;detail:string;type:"hidden"|"public"|"check"|"format";start:number;end:number;value?:string};

// Half-open positions come from the same decoder as the Rust SDK. For a
// byte string the start skips CBOR's length prefix, even for an empty one.
export function layout(op:Operation,readable:boolean){
  const bytes:Span[]=[];
  const add=(item:Span)=>{if(item.end>item.start)bytes.push(item)};
  let start=0;
  for(const [name,at,end] of op.layout){
    const length=end-at;
    if(start<at)add({
      id:"format",title:"How to read the record",type:"format",start,end:at,
      detail:"The first byte says how many fields to read. Each field has a name. For a group of bytes the record also gives its length. Sync uses a format called CBOR. It always writes these fields in the same order."
    });
    const field=(title:string,detail:string,value?:string)=>add({id:name,title,detail,value,start:at,end,type:"public"});
    switch(name){
      case "ct":
        if(readable){
          add({id:"prefix",start:at,end:at+op.tag_bytes,title:"Mark for a readable change",type:"format",
            detail:"A fixed label tells the device it can read the contents directly. The space must also allow this. The device still checks the signature on the batch."});
          add({id:name,title:"Readable contents",start:at+op.tag_bytes,end,type:"public",
            detail:"The server can read these bytes. They include the kind of data, the app’s change and any extra bytes that round up the size."});
        }else{
          add({id:name,title:"Hidden contents",start:at,end:end-op.tag_bytes,type:"hidden",
            detail:"The device uses the change key to hide the contents. These bytes include the details of the edit and any extra bytes that round up the size. The file itself can live in a separate object."});
          add({id:"tag",title:"Check for the contents",start:end-op.tag_bytes,end,type:"check",
            detail:"The last "+op.tag_bytes+" bytes of ct form the authentication tag. The phone uses its key to check the hidden contents and the associated data together. It only opens the change if the check passes."});
        }
        break;
      case "kind":field("Kind of change","This tells the server how to handle the change. For example, a Version record can give a file a new set of contents.",op.kind);break;
      case "epoch":field("Key number",readable?"This number records the period for the space. The device needs no secret to read this change.":"The phone uses this number to find the right space key. The device makes the change key from it.",String(op.epoch));break;
      case "nonce":field("Nonce",readable?"A change the server can read puts zeros in this field.":"The writer picks a fresh random number for this change. The reader needs the same number and the change key to open it. The number can travel in the open.",readable?"All zeros":length+" random bytes");break;
      case "plain":field("Details for the server",op.version_id?"The server needs the version ID to keep track of which versions still exist. It can do this without the file name.":"The server uses these details to manage storage and access. The fields depend on the kind of change.",op.version_id?"Version "+brief(op.version_id,12):undefined);break;
      case "suite":field("Set of methods","Devices use this number to agree on which methods to use for keys, encryption and signatures.",String(op.suite));break;
      case "version":field("Record format","This number tells the phone how to read the record. The file has its own version ID.",String(op.version));break;
      case "node_tag":field("File label",/^0+$/.test(op.tag)?"All zeros mean that the change applies to the space as a whole.":"The server can group changes with the same label. The label stays the same when you rename the item.",brief(op.tag,13));break;
      default:field(name,"A field in this version of the record.");
    }
    start=end;
  }
  return bytes;
}
export function summaries(bytes:Span[]){
  const items=new Map<string,Span&{size:number}>();
  for(const span of bytes){
    const prev=items.get(span.id);
    items.set(span.id,{...span,size:(prev?.size??0)+span.end-span.start});
  }
  return [...items.values()].sort((a,b)=>Number(a.id==="format")-Number(b.id==="format"));
}
