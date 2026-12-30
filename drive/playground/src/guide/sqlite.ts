import {walk,walkEdits} from "../walk";
import {signedBatches} from "../security";
import type {Grid,Output} from "../model";
import {expect,delta,fact,keys,online,position,sync,table,type Illustration,type Lesson} from "./lesson";

type Copy={
  view:Grid;
  conflicts:{token:string;column:string;options:{value:string}[]}[];
  status:{seq:number;conflicts:number;pending:number;transactions:number};
};
const {name,schema,seed,view}=walk;
const refresh=()=>[...sync(0,1,0),{op:"sql-refresh",view},{op:"sql-refresh",view,device:1}];
function row(copy:Copy){
  expect(copy.view?.rows.length===1,"Sync could not find the walk in the app database.");
  const [place,birds,tags,notes]=copy.view.rows[0];
  return {place:String(place),birds:Number(birds),tags:(JSON.parse(String(tags)) as string[]).join(", "),notes:String(notes)};
}
function pair(values:Output[],same=true){
  const [a,b]=values.slice(-2) as unknown as Copy[];
  if(same)expect(JSON.stringify(a.view)===JSON.stringify(b.view),"The results on the devices differ.");
  return {a,b,laptop:row(a),phone:row(b)};
}
function compare(values:Output[],options=false):Illustration{
  const {laptop:l,phone:p}=pair(values,false);
  return {kind:"rows",columns:["Column","Laptop","Phone"],rows:[
    ["Place",options?"Two choices":l.place,options?"Two choices":p.place],
    ["Birds",l.birds,p.birds],["Tags",l.tags,p.tags],["Notes",l.notes,p.notes]
  ]};
}

export const sqlite:Lesson={
  id:"sqlite",short:"Sync a SQLite table",scene:"sql",title:"How many birds did you count?",
  lead:"Your birdwatching app keeps a table of walks. On one walk you record birds on two devices. Both devices start with the same eight birds.",
  intro:()=>({
    title:"One table on each device",
    text:"SQLite is a database that runs inside an app. It keeps data in tables. One row in this table describes one walk. Each column holds a detail about the walk, such as the place or the number of birds.\n\nYou use a language called SQL to tell SQLite what to do. In this lesson the guide writes the SQL for you.",
    more:["Where does the server keep the table?","The devices each have a copy. In this private space the server stores encrypted changes to the rows. It has its own database for keeping track of changes. It does not run the app’s SQL or have a table of walks."]
  }),
  steps:[
    {
      label:"Table",title:"Save the first eight birds",prompt:"Both devices need the same table. Once the laptop adds the walk, the phone can get the change.",
      button:"Open both tables",
      commands:()=>[{op:"sql-open",name,schema,view,seed},...sync(0,1,0),{op:"sql-open",name,schema,view,device:1},...refresh()],
      explain:({state,values})=>{
        const {phone}=pair(values);
        expect(phone.birds===8&&!Object.hasOwn(state.tables,"walk"),"The phone needs a local table with the first eight birds.");
        return {
          title:"Each screen shows eight birds",
          text:"Both devices asked SQLite to read the same row. The row has the ID 1. The app can use that ID to find the walk even if someone changes the name of the place.",
          picture:compare(values),
          samples:[{label:"How each device reads the row",value:view,hex:true}],
          more:["How does the app set up this table?","The app gives Sync the list of columns, their types and the ID that picks out a row. Together they make a schema. The app also tells Sync how to combine edits to each column.\n\n"+schema.ddl],
          links:[["See the server’s tables",table("log")]]
        };
      }
    },
    {
      label:"Count",title:"Count different birds offline",prompt:"The laptop records two gulls. Choose how many ducks to add on the phone. Each device also adds a label, edits a note and changes the name of the place.",
      choices:["3 ducks","4 ducks"],button:"Count the birds",
      commands:({input})=>[online(0,false),online(1,false),...walkEdits(parseInt(input)).map((sql,device)=>({op:"sql-run",device,sql,view}))],
      explain:({state,values,input,past})=>{
        const {laptop,phone}=pair(values,false);
        expect(laptop.birds===10&&phone.birds===8+parseInt(input)&&position(state)===position(past[0].run.state),"The devices need two independent counts.");
        return {
          title:"Both totals include the first eight",
          text:"The laptop now shows "+laptop.birds+". The phone shows "+phone.birds+". If you add those totals, you count the first eight twice. The app needs to add just the new birds.",
          picture:compare(values),
          status:[laptop.birds+" birds","8 in the last shared copy",phone.birds+" birds"],
          more:["What SQL did each device run?","The first command ran on the laptop. The second ran on the phone. Each device ran its command on its own copy of the table.\n\n"+walkEdits(parseInt(input)).join("\n\n")]
        };
      }
    },
    {
      label:"Sync",title:"Let the apps compare their changes",prompt:"Pick the total you expect to see when the two devices come back online.",
      choices:["13 birds","14 birds","Add both totals"],button:"Sync the counts",
      commands:()=>[online(0,true),online(1,true),...refresh()],
      explain:({state,past,input,values})=>{
        const {a,b,laptop}=pair(values);
        const added=parseInt(past[1].input);
        const count=8+2+added;
        const ops=signedBatches(state,state.home).filter(r=>r.seq>position(past[1].run.state));
        expect(laptop.birds===count&&laptop.tags==="dawn, ducks, gulls"&&laptop.notes==="Cold. Quiet. Mist."&&a.conflicts[0]?.column==="place"&&b.status.conflicts===1&&ops.length,"Sync did not combine the two counts, labels and notes.");
        return {
          title:"The app counted "+count+" birds",
          text:(parseInt(input)===count?"Your count matches. ":"")+"The app added the new birds to the first count. It kept both new labels and both edits to the note. The devices still need you to choose a place.",
          picture:compare(values,true),
          facts:[fact("Starting count",8),fact("Gulls",2),fact("Ducks",added),fact("Groups of changes on the server",ops.length,keys(state.home,"envelope",ops.at(-1)!.seq))],
          more:["Why do the columns behave differently?","The birds column adds the differences because it is a counter. The labels form a set, so each label appears only once. The notes use a text document so that they can keep edits to different words.\n\nThe place uses a register. It remembers different choices that people made without seeing each other’s change. A query can show one name while the app still has both choices."],
          links:[["See an encrypted row change",keys(state.home,"envelope",ops.at(-1)!.seq)]]
        };
      }
    },
    {
      label:"Pick",title:"Choose a name for the walk",prompt:"The app can count the birds, but it cannot decide which place you meant. Choose one name on the laptop.",
      choices:["East bank","North pier"],button:"Keep this name",
      commands:({past,input})=>{
        const {a}=pair(past[2].values);
        const choice=a.conflicts[0].options.findIndex(x=>x.value===input);
        expect(choice>=0,"The place you chose is missing from this row.");
        return [{op:"sql-resolve",view,choice,token:a.conflicts[0].token},...refresh()];
      },
      explain:({state,past,input,values})=>{
        const {a,b,phone}=pair(values);
        expect(a.status.conflicts===0&&b.status.conflicts===0&&phone.place===input&&phone.birds===pair(past[2].values).laptop.birds,"The devices did not agree on a place.");
        return {
          title:"Both devices show "+input,
          text:"Your choice changed only the place, so the count stayed at "+phone.birds+". You can still ask the app to show the walk as it was before you added the gulls or ducks.",
          picture:compare(values),facts:[delta("Choices left to make",1,a.status.conflicts),fact("Last change",a.status.seq,table("log"))],
          links:[["Check who sent your choice",keys(state.home,"signature",a.status.seq)]]
        };
      }
    },
    {
      label:"Look back",title:"Read the first count again",prompt:"Run the same query on the first draft. Leave today’s numbers alone.",
      button:"Read the earlier row",commands:({past})=>[{op:"sql-at",seq:pair(past[0].values).a.status.seq,sql:view},{op:"sql-query",sql:view}],
      explain:({values,past})=>{
        const [old,now]=values.map(v=>(v.result as Grid).rows[0]);
        expect(old[1]===8&&now[1]===pair(past[3].values).phone.birds,"The app could not find both counts.");
        return {
          title:"You can read the past without changing the present",
          text:"The laptop used the saved changes to show the earlier row. The next query still found today’s count. To try your own SQL, open the playground and choose “Bird count”.",
          picture:{kind:"rows",columns:["Copy","Place","Birds"],rows:[["Earlier",String(old[0]),Number(old[1])],["Now",String(now[0]),Number(now[1])]]},
          more:["Can I use my own table?","In SQLite sync, open “Schema & merge rules”. You can write a table definition and choose rules for its columns. You can also import a matching SQLite file. The app needs a way to identify each row. Some SQLite features have limits. The playground reports any rule or table it cannot use."]
        };
      }
    }
  ],
  takeaway:"Each device runs SQL locally. The app chooses how to combine edits to each column. The server stores encrypted changes."
};
