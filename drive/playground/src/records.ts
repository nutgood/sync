import { compare, inRange, replay, writes, type Change, type Entry, type Row, type Run, type Table, type Tables } from "./model";

export type Decoded = Record<string,string>;
const width = { id16: 16, id32: 32, u16: 2, u32: 4, u64: 8, ms: 8 };
const decoder = new TextDecoder();

// The server publishes the component names and types from the same macro
// that builds its storage keys. Keep u64 values exact, even beyond 2^53.
export function decodeKey(t:Table, key:string):Decoded {
  let i=0;
  const values:Decoded={};
  for(const [name,kind] of t.components) {
    if(kind==="str") {
      const bytes:number[]=[];
      let ended=false;
      while(i<key.length){
        const code=parseInt(key.slice(i,i+=2),16);
        if(code===0){
          const next=key.slice(i,i+=2);
          if(next==="00"){ended=true;break}
          if(next!=="ff")return {};
        }
        bytes.push(code);
      }
      if(!ended)return {};
      values[name]=decoder.decode(Uint8Array.from(bytes));
    }else{
      const end=i+width[kind]*2;
      if(end>key.length)return {};
      const hex=key.slice(i,end);
      values[name]=kind.startsWith("id")?hex:BigInt("0x"+hex).toString();
      i=end;
    }
  }
  return i===key.length?values:{};
}

export function displayKey(key:string,n=8){
  return key.length>n*2+2?key.slice(0,n)+"…"+key.slice(-n):key;
}

export function fields(row?:Row):Record<string,unknown>{
  if(!row)return {};
  if(row.count!==undefined)return {n:row.count};
  if(row.fields&&Object.keys(row.fields).length)return row.fields;
  return {digest:row.digest,bytes:row.bytes};
}

export function text(value:unknown){
  if(value===undefined)return "—";
  if(value===null||typeof value==="object")return JSON.stringify(value);
  return String(value);
}

export function involves(c:Change,key:string){
  return c.key===key||c.keys?.includes(key)||c.op==="range"&&inRange(key,c.from,c.to);
}

export type Pair={table:string;key:string;before?:Row;after?:Row};
export function pairs(table:string,before:Table,after:Table){
  const old=new Map(before.rows.map(r=>[r.key,r]));
  const results:Pair[]=after.rows.map(row=>{
    const prior=old.get(row.key);
    old.delete(row.key);
    return {table,key:row.key,before:prior,after:row};
  });
  for(const [key,row] of old)results.push({table,key,before:row});
  return results;
}

// Collapse repeated writes to the same key in a single transaction. For a
// rollback we compute the attempted changes separately. They never enter
// the map, row browser, SQL console or the next transaction's starting state.
export function transactionRows(run:Run,tx:Entry){
  const before=replay(run.start.tables,run.events,tx.id-1);
  const after=replay(before,[{...tx,ok:true}],tx.id);
  const changed=new Set(tx.ops?.filter(c=>writes.has(c.op)).map(c=>c.table));
  return [...changed].flatMap(table=>pairs(table,before[table],after[table]))
    .filter(r=>compare(r.after,r.before));
}

export function keyTarget(name:string,value:string,tables:Tables){
  const lookup:Record<string,string>={
    account_id:"account",owner:"account",subject_id:"account",writer:"account",
    space_id:"space",parent_id:"space",child_id:"space",library_id:"space",
    chunk_id:"blob",manifest_id:"blob",invite_id:"invite",token_hash:"session",namespace:"ns_manifest"
  };
  const table=lookup[name];
  if(!table)return;
  const target=tables[table];
  const row=target.rows.find(r=>name==="namespace"?decodeKey(target,r.key).namespace===value:r.key===value);
  if(row)return {table,key:row.key};
  if(name==="token_hash"&&tables.link_token.rows.some(r=>r.key===value)){
    return {table:"link_token",key:value};
  }
}
