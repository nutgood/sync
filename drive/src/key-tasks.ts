import { prepare, claim, type Handoff } from "./reload";
import { passwordKey, Replica, type Protection } from "./store";

export type Saved = {
  username:string; salt:string; label:string; display:string; provider?:string; emailUnverified?:boolean;
  unlock:number[]; token?:{value:string;expires:number};
};

export type KeyJobs = {
  unlock: [{instance:string;user:string;mode:Protection;password:string}, Uint8Array<ArrayBuffer>];
  prepare: [{scope:string;saved:Saved;expires:number}, Handoff|undefined];
  claim: [{scope:string;pass:Handoff}, Saved];
};
type Request = {[K in keyof KeyJobs]:{op:K}&KeyJobs[K][0]}[keyof KeyJobs];

export async function runKeyJob(request:Request) {
  switch (request.op) {
    case "claim": return claim<Saved>(request.scope,request.pass);
    case "prepare": return prepare(request.scope,request.saved,request.expires);
    case "unlock": {
      const {instance,user,mode}=request;
      const password = request.password ? await passwordKey(request.password) : undefined;
      request.password="";
      return Replica.unlockProvider({mode,password},instance,user);
    }
  }
}

// Some shared workers support Web Crypto but cannot clone a CryptoKey
// to IndexedDB. Exercise the capability, independent of the browser name.
export const localKeyStorage = (async()=>{
  try {
    const key = await crypto.subtle.generateKey({name:"AES-GCM",length:256},false,["encrypt","decrypt"]);
    return !structuredClone(key).extractable;
  } catch { return false; }
})();
