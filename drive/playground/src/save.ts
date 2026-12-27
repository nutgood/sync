export function save(name:string,blob:Blob){
  const a=document.createElement("a");
  a.download=name;
  const url=URL.createObjectURL(blob);
  a.href=url;
  a.click();
  setTimeout(()=>URL.revokeObjectURL(url),10000);
}
