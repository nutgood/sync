export function save(name:string,blob:Blob){
  const a=document.createElement("a");
  a.download=name;
  const url=URL.createObjectURL(blob);
  a.href=url;
  a.click();
  setTimeout(()=>URL.revokeObjectURL(url),10000);
}

export function download(name:string,base64:unknown,kind="application/octet-stream"){
  const body=Uint8Array.from(atob(String(base64)),c=>c.charCodeAt(0));
  save(name,new Blob([body],{type:kind}));
}
export async function encode(file:File){
  const data=new Uint8Array(await file.arrayBuffer());
  let raw="";
  for(let i=0;i<data.length;i+=32768)raw+=String.fromCharCode(...data.subarray(i,i+32768));
  return btoa(raw);
}
