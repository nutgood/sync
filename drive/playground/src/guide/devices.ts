import {brief} from "../model";
import {accountChain, keyPeriod} from "../security";
import {delta,expect,fact,keys,request,sync,table,type Lesson} from "./lesson";

type Member={label:string;id:string;keys:number};
export const devices:Lesson={
  id:"pairing",short:"A new device",title:"Let a new device join",
  scene:"devices",actors:["Laptop","Tablet"],
  lead:"You sign in on a tablet. Is that enough to read the private files on your laptop?",
  intro:s=>({
    title:"Your account and your devices",
    text:"Your account tells Sync who you are. Your laptop and phone use that account, but each device has its own keys. Sync keeps a record of the devices that can act for the account.",
    facts:[fact("Devices with this account",s.devices.filter(d=>d.account===s.devices[0].account).length,keys(s.home))],
    more:["How does sign-in work?","In a normal sign-in, a service that knows you tells the server who you are. Sync uses OpenID Connect for this. The guide uses a test service inside your browser. Signing in does not give that service the keys to your files."]
  }),
  steps:[
    {
      label:"Sign in",title:"See which devices can sign in",prompt:"Sign the laptop out. The guide will sign it back in and ask for the list of devices.",
      button:"Sign out and back in",
      commands:()=>[{op:"id-session"},{op:"id-devices"}],
      explain:({state,values,requests})=>{
        const devices=values[1].devices as Member[];
        expect(values[0].id===state.devices[0].account&&devices.length===2,"Sync did not find both devices after sign-in.");
        return {
          title:"Same account, two device IDs",
          text:"Each device has a different number called an ID. The server uses it to tell the devices apart. The tablet still needs a way to open your files.",
          picture:{kind:"rows",columns:["Device","First part of its ID"],rows:devices.map(d=>[d.label,brief(d.id,12)])},
          more:["What is a session?","After sign-in, the device proves that it holds its private keys. It agrees on a temporary secret with the server. They use that secret to confirm later requests. This period of access is a session."],
          links:[["See the sign-in request",request(requests.find(e=>e.method==="POST"&&e.path==="/v1/sessions"))],["See the devices",table("chain")]]
        };
      }
    },
    {
      label:"Ask",title:"Choose what the tablet can open",prompt:"The main account key opens Studio, where you keep your private files. If you give the tablet a separate key, it can start with its own files.",
      choices:["Give access to Studio","Use a separate key"],button:"Ask to join",
      commands:({input})=>({op:"id-request",own:input==="Use a separate key"}),
      explain:({values,state})=>{
        const r=values[0];
        return {
          title:"The laptop got the request",
          text:"The tablet and laptop each show a short code and a second value called a fingerprint. The guide compared both values on both devices. They match.",
          facts:[fact("Device",String(r.label)),fact("Code",String(r.code)),fact("Fingerprint",String(r.fingerprint))],
          more:["What does a match tell me?","A match helps you make sure that you approve the request from the tablet in front of you. For a real device, compare the values on both screens before you approve it."],
          links:[["See the request",table("enrollment")],["See the account history",keys(state.home)]]
        };
      }
    },
    {
      label:"Approve",title:"Approve the tablet",prompt:"Approve the request on the laptop. See how many spaces the tablet can open.",
      button:"Approve the tablet",
      commands:()=>[{op:"id-approve"},{op:"id-devices"}],
      explain:({past,values,state})=>{
        const own=past[1].input==="Use a separate key";
        const chain=accountChain(state,state.devices[0].account);
        const after=values[1].devices as Member[];
        expect(values[0].approved&&values[0].spaces===(own?0:1)&&after.length===3,"The tablet did not get the access you chose.");
        return {
          title:own?"The tablet joined without Studio":"The tablet can open Studio",
          text:own?"The tablet has a key of its own. It can sign in, but its new key cannot open the old files in Studio.":"The laptop sent a copy of the main account key that only the tablet can open. The tablet can now use that key to get the key for Studio.",
          facts:[delta("Devices on the account",(past[0].values[1].devices as Member[]).length,after.length,table("chain",chain.at(-1)?.key)),
            fact("Spaces on the tablet",Number(values[0].spaces),keys(state.home))],
          more:["How can a key travel safely?","Each device has a pair of keys. Another device uses the public part to protect a secret for the new device. The new device needs the private part to open its copy. Sync calls an encrypted copy of a key a wrap."],
          links:[["Follow the keys",keys(state.home,"secrets")]]
        };
      }
    },
    {
      label:"Remove",title:"Remove the tablet",prompt:"Remove the tablet from the account. See whether Studio needs a new key.",
      button:"Remove the tablet",
      commands:()=>[{op:"id-revoke"},{op:"id-devices"},...sync(0,1)],
      explain:({state,run,values,past})=>{
        const old=keyPeriod(run.start,state.home);
        const period=keyPeriod(state,state.home);
        const before=past[2].values[1].devices as Member[];
        const after=values[1].devices as Member[];
        expect(values[0].revoked===before.find(d=>d.label==="Tablet")?.id&&after.length===2,"The tablet is still on the account.");
        const independent=Number(values[0].unrotated);
        return {
          title:"The tablet left the account",
          text:old===period?"The tablet never had the key for Studio, so Studio kept the same key.":"The tablet had the main account key. Sync replaced that key and changed the key for Studio. This protects later changes. It cannot erase a copy that someone already saved.",
          facts:[delta("Devices on the account",before.length,after.length,table("chain",accountChain(state,state.devices[0].account).at(-1)?.key)),
            delta("Key number for Studio",old,period,keys(state.home)),
            ...(independent?[fact("Separate keys without a replacement",independent)]:[])],
          more:["What is a key number?","The first space key has number 0. Each time the space gets a new key, the number goes up by one. Sync calls the time under one key an epoch."+(independent?" In this run, no other device held the tablet’s separate key. No device could replace it.":"")],
          links:[["See the change in access",keys(state.home)]]
        };
      }
    }
  ],
  takeaway:"Signing in identifies the account. The keys that a device holds decide which private files it can read. Restart the lesson to try the other choice."
};
