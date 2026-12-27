import {brief} from "../model";
import {isReadable} from "../security";
import {expect,fact,keys,request,table,type Lesson} from "./lesson";

export const homes:Lesson={
  id:"homes",short:"Sign in to a library",title:"What does a new device get at sign-in?",
  scene:"spaces",actors:["Owner","New device"],
  lead:"Imagine a family library that the server can read. You also keep a diary in a private vault. Can a new device open the library before you approve it for the vault?",
  intro:()=>({
    title:"Give the app a place to start",
    text:"The first folder an app opens is its home. Sync remembers which space to use for an account and an app. Each app has a name in Sync called a namespace.\n\nFor this lesson, we’ll use a separate account on a server that lets people sign in to a library the server can read.",
    status:["First device","Sign-in allowed","No access yet"],
    more:["Can every server do this?","No. The person who runs the server has to allow spaces the server can read. They also have to allow access to those spaces through sign-in. The usual setting for a new space is end-to-end encryption."]
  }),
  steps:[
    {
      label:"Choose",title:"Make the library the home",prompt:"The first device will save the opening hours in the Library. Then it will set up a recovery key and put a private note in the Vault.",
      button:"Set up both spaces",
      commands:()=>({op:"id-homes"}),
      explain:({values,state})=>{
        const {home,vault}=values[0];
        const a=state.tables.space.rows.find(r=>r.key===home);
        const b=state.tables.space.rows.find(r=>r.key===vault);
        expect(a&&b&&isReadable(a)&&!isReadable(b)&&a.fields?.owner===b.fields?.owner,"The two spaces need one owner and different access rules.");
        return {
          title:"One account owns both spaces",
          text:"The app will look for the Library when this person signs in again. The server can read the opening hours. It holds an encrypted copy of the diary.",
          facts:[fact("Library ID",brief(a.key,12),table("space",a.key)),fact("Vault ID",brief(b.key,12),table("space",b.key))],
          links:[["See the keys for the Vault",keys(b.key)]],
          status:["Owns both","Library is home","No access yet"]
        };
      }
    },
    {
      label:"Open",title:"Sign in on a new device",prompt:"Leave the first device out of this step. Which spaces can the new device open with sign-in alone?",
      choices:["Only the Library","Both spaces","Neither space"],button:"Try both spaces",
      commands:()=>({op:"id-home-open"}),
      explain:({state,past,values,input,requests})=>{
        const r=values[0];
        const original=past[0].values[0];
        const auth=requests.find(e=>e.path==="/v1/me/plaintext");
        const options=requests.find(e=>e.path?.startsWith("/v1/me/sign-in/"));
        expect(auth&&options&&r.home===original.home&&r.account===original.account&&!r.private&&r.text==="Open at 9.","The new device did not get the expected access.");
        return {
          title:input==="Only the Library"?"Yes, only the Library":"The new device can open the Library alone",
          text:"The new device asked which kind of sign-in it could use. The server let it join with a key for spaces the server can read. That key gives no access to the Vault.",
          samples:[{label:"Hours on the new device",value:String(r.text)}],
          facts:[fact("Home ID",brief(String(r.home),12),table("space",String(r.home))),fact("Vault access",r.private?"Yes":"No",keys(String(original.vault))),fact("Same account",brief(String(r.account),12),table("account",String(r.account)))],
          links:[["See the sign-in choice",request(options)],["See the grant",request(auth)]],
          more:["What if the home is private?","An app can ask the server for the kind of home before it starts to sign in. An existing home keeps its access rules even if the server changes the default. A device still needs the right account key to open a private home."],
          status:["Owns both","Same home","Library only"]
        };
      }
    }
  ],
  takeaway:"Access depends on the space and the keys on this device. Two devices can use the same account and still open different files."
};
