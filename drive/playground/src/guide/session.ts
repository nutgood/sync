import {quantity, type Snapshot} from "../model";
import {expect,fact,request,table,type Lesson} from "./lesson";

const hour=3600000;
function newest(s:Snapshot){
  const rows=s.tables.session.rows.filter(r=>r.fields?.device_id===s.devices[0].id);
  const row=rows.sort((a,b)=>Number(b.fields?.created_ms)-Number(a.fields?.created_ms))[0];
  expect(row?.fields,"The server could not find a session for the laptop.");
  return row;
}
export const session:Lesson={
  id:"sessions",short:"How sign-in works",title:"How does the server know it’s your laptop?",
  scene:"devices",
  lead:"Your laptop and phone use the same account. When the laptop asks for a file, the server also needs to know which device sent the request.",
  intro:()=>({
    title:"A name and a device",
    text:"A sign-in service tells the server which account you use. The laptop also proves that it holds a private key for a device on that account. The laptop and the server can then use a temporary key for their requests. This period of access is a session.",
    more:["What runs in this page?","A normal app can use a sign-in service that follows the OpenID Connect rules. People often call it OIDC. This page uses a test service in your browser. The client and the server still use the Sync code to start a session and check requests."],
    status:["Has a device key","Checks requests","Own session"]
  }),
  steps:[
    {
      label:"Sign in",title:"Start a new session",prompt:"Sign the laptop out and back in. Look for the message that proves the laptop holds its signing key.",
      button:"Start a session",
      commands:()=>({op:"id-session"}),
      explain:({state,requests})=>{
        const row=newest(state);
        const start=requests.find(e=>e.path==="/v1/sessions");
        const proof=requests.find(e=>e.path?.endsWith("/prove"));
        const me=requests.at(-1);
        expect(start&&proof&&me?.signed,"Sync could not find the proof and the first request.");
        const minutes=(Number(row.fields?.expires_ms)-Number(row.fields?.created_ms))/60000;
        return {
          title:"The laptop signed the answer",
          text:"The server used the laptop’s public key to send it a secret. The laptop signed a record of the exchange. Once the server accepted that proof, both had the same temporary key.",
          picture:{kind:"wire",peer:"Laptop",messages:[
            {caption:"Ask for a session",right:true,target:request(start)},
            {caption:"Send a challenge",target:request(start)},
            {caption:"Send the signed answer",right:true,target:request(proof)},
            {caption:"Give the session a token",target:request(proof)}
          ]},
          facts:[fact("Session length",minutes+" minutes",table("session",row.key))],
          more:["What did the laptop sign?","Each side picked a fresh random value called a nonce. The laptop signed both values, the server address, the account and device IDs and the server’s message for the laptop.\n\nThe server checked the signature with the laptop’s public signing key. The laptop used its other private key to get the shared secret. Each side used the secret, both IDs and both random values to make a session key called K_sess."],
          status:["Signed in","Proof accepted","Own session"]
        };
      }
    },
    {
      label:"Ask",title:"Ask for the list of devices",prompt:"Choose when the laptop asks. You can move the clock forward to see what happens when the session ends.",
      choices:["In one minute","In two hours"],button:"Ask for devices",
      commands:({input})=>[{op:"advance",seconds:input==="In one minute"?60:2*hour/1000},{op:"id-devices"}],
      explain:({state,run,requests,values})=>{
        const old=newest(run.start);
        const row=newest(state);
        const proof=requests.find(e=>e.path?.endsWith("/prove"));
        const signed=requests.filter(e=>e.signed&&e.auth==="Session");
        expect(signed.length&&!!proof===(row.key!==old.key),"Sync could not match the request to its session.");
        return {
          title:proof?"The laptop started another session":"The same session still works",
          text:(proof?"The old session ended. The laptop gave a new proof before it asked for the list.":"The laptop could ask right away.")+" It sent a token and a short code with each request. The server used the token to find the session. It used the temporary key to check the code.",
          facts:[fact("New proof",proof?"Yes":"No",proof?request(proof):table("session",row.key)),fact("Requests with a code",signed.length,request(signed[0])),fact("Devices",quantity((values.at(-1)!.devices as unknown[]).length,"device"),table("chain"))],
          more:["Is this code a signature?","Both sides know the temporary key. Either side can make this code. Sync calls it a message authentication code, or MAC. It covers the method, the address after the server name, a hash of the body and the time. Sync uses BLAKE3 with the session key to make it.\n\nA device signature has a different use. Other devices can check it without a shared secret. Only the device that holds the private signing key can make it."],
          status:["Got the list","Checked the code","Own session"]
        };
      }
    },
    {
      label:"Live",title:"Open a live connection",prompt:"An app can keep a connection open to hear about new changes. Start one on the laptop. Follow the first four messages before the guide closes the connection.",
      button:"Connect once",
      commands:()=>[{op:"live",on:true},{op:"wait-live"},{op:"live",on:false}],
      explain:({run})=>{
        const messages=run.events.filter(e=>e.kind==="frame").slice(0,4);
        expect(messages.map(e=>e.frame).join()==="HELLO,CHALLENGE,PROVE,WELCOME","The live connection did not finish its first exchange.");
        return {
          title:"The laptop used the session again",
          text:"The laptop opened a connection called a WebSocket. Each side sent a new random value. The laptop used its session key to make a code for both values. The server checked that code before it let the laptop listen.",
          picture:{kind:"wire",peer:"Laptop",messages:messages.map((m,i)=>({caption:m.frame+" · "+["Ask to connect","Send a challenge","Send the code","Accept"][i],right:m.direction==="up",target:request(m)}))},
          more:["Can that key open a file?","No. The server knows the session key. The keys that protect private files stay with the people who have access. Clients also make separate keys for live messages such as a cursor position."],
          status:["Test complete","Accepted","Own session"]
        };
      }
    }
  ],
  takeaway:"Sign-in tells Sync which account you use. A signature proves which device opened the session. The temporary key lets the server check later requests."
};
