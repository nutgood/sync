import {keyPeriod} from "../security";
import {delta,expect,fact,keys,request,table,type Lesson} from "./lesson";

export const links:Lesson={
  id:"links",short:"A link for visitors",title:"How can a visitor open one file?",
  scene:"sharing",actors:["Laptop","Visitor"],
  lead:"You want to send a concert time to someone who has no account. A link can give them a way to get the file and a key to read it.",
  intro:()=>({
    title:"Anyone with the link can read",
    text:"The laptop puts a secret at the end of the link. The visitor’s app uses it to make a pass called a token. The app shows the token to the server. It uses the same secret to get the right keys on the visitor’s device.",
    more:["Where does the secret go?","It follows the # sign in the web address. A browser keeps this part of the address when it asks the server for a page. The app can read it. Anyone who gets the full link can use the secret too.\n\nThis lesson keeps the link in the browser and opens it with a new client. It never publishes a web address."],
    status:["Owns the note","Keeps a copy","No account"]
  }),
  steps:[
    {
      label:"Share",title:"Write the concert time",prompt:"Make a link that lets a visitor read your note. You will see the visitor’s access record.",
      field:{label:"Note",initial:"The concert starts at 7."},button:"Make a read-only link",
      commands:({input})=>({op:"share-link",text:input}),
      explain:({values,state})=>{
        const id=String(values[0].space);
        const member=state.tables.member.rows.find(r=>r.key.startsWith(id)&&r.fields?.kind==="link");
        const token=state.tables.link_token.rows[0];
        expect(member?.fields?.role==="reader"&&token,"The server could not find the link’s reader record.");
        return {
          title:"The file now has its own access rules",
          text:"The laptop gave this file a space of its own. The server treats the link as a member of that space. It keeps a hash of the token so it can look up the link when a visitor uses it.",
          facts:[fact("Role","Reader",table("member",member.key)),fact("Links on the server",state.tables.link_token.rows.length,table("link_token",token.key)),fact("Space key number",keyPeriod(state,id),keys(id))],
          more:["How can a member be a link?","The laptop uses the link secret to make a pair of keys. It uses the public key to give the link a protected copy of the space key. A visitor with the link can make the same private key to open that copy."],
          status:["Owner","Reader added","Has the link"]
        };
      }
    },
    {
      label:"Open",title:"Open the note as a visitor",prompt:"Start a new client with no account. Give it the link and look at how it asks for the file.",
      button:"Read as a visitor",
      commands:()=>({op:"share-link-read"}),
      explain:({past,requests,values})=>{
        const r=requests.find(e=>e.auth==="Link");
        expect(r&&values[0].text===past[0].input&&!requests.some(e=>e.auth==="Session"),"The visitor could not read the note with the link alone.");
        return {
          title:"The visitor read the note without signing in",
          text:"The server accepted the token and sent the encrypted file. The visitor’s app got the space key from the link and used it to read the note. The link gives no access to the folder above the file.",
          samples:[{label:"On the visitor’s device",value:String(values[0].text)}],
          facts:[fact("Requests with the link token",requests.filter(e=>e.auth==="Link").length,request(r)),fact("Requests with an account session",0,request())],
          status:["Owner","Token accepted","Note open"]
        };
      }
    },
    {
      label:"Remove",title:"Stop sharing",prompt:"Remove the link from the space. See which records change on the server.",
      button:"Remove this link",
      commands:()=>({op:"share-link-revoke"}),
      explain:({state,run,past})=>{
        const id=String(past[0].values[0].space);
        expect(!state.tables.link_token.rows.length&&keyPeriod(state,id)>keyPeriod(run.start,id),"The server still lists this link.");
        return {
          title:"The space has a new key",
          text:"The server removed the token from its list. The laptop made a new space key for later changes. It gave no copy of that key to the link.",
          facts:[delta("Links",run.start.tables.link_token.rows.length,state.tables.link_token.rows.length,table("link_token")),delta("Space key number",keyPeriod(run.start,id),keyPeriod(state,id),keys(id))],
          status:["Owner","Link removed","Has old copy"]
        };
      }
    },
    {
      label:"Retry",title:"Try the old link again",prompt:"Start with an empty device so the visitor cannot use a saved copy.",
      denial:{device:"Visitor",status:401,code:"unauthorized"},
      button:"Try the old link",
      commands:()=>({op:"share-link-read"}),
      explain:({run})=>{
        const denied=run.events.find(e=>e.kind==="response"&&e.device==="Visitor"&&e.status===401);
        expect(denied,"The server did not refuse the old link.");
        return {
          title:"The server refused the link",
          text:"The server replied with the number 401. It no longer accepts the token. The visitor can still read any copy they kept earlier.",
          facts:[fact("Server reply","401",request(denied))],
          status:["Owner","Access denied","No new copy"]
        };
      }
    }
  ],
  takeaway:"A link gives access to anyone who has it. Removing the link stops later requests. It cannot erase copies that a visitor already saved."
};
