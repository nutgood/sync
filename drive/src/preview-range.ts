// Retry just the missing bytes. The supplied reader pins its request to
// the original file version. Cancellation closes the wait as well as I/O.
export async function previewRange(
  read:()=>Promise<Blob>, length:number, signal:AbortSignal,
):Promise<Blob> {
  for(let attempt=0;;attempt++){
    signal.throwIfAborted();
    try{
      const bytes=await read();
      signal.throwIfAborted();
      if(bytes.size!==length) throw Error("The preview was interrupted. Reopen the file to try again.");
      return bytes;
    }catch(error){
      signal.throwIfAborted();
      if(attempt>=2) throw error;
      await new Promise<void>((resolve,reject)=>{
        const timer=setTimeout(()=>{signal.removeEventListener("abort",cancel);resolve();},150*3**attempt);
        function cancel(){clearTimeout(timer);reject(signal.reason);}
        signal.addEventListener("abort",cancel,{once:true});
      });
    }
  }
}
