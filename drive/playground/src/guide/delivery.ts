import {bytes,type Output} from "../model";
import {postcard} from "../postcard";
import type {Graph} from "../references";
import {delta,expect,fact,request,table,type Lesson} from "./lesson";

function graph(value:Output){
  const g=value as unknown as Graph;
  expect(g.feed,"The reader could not open the list of changes.");
  return {...g,feed:g.feed};
}
const next={op:"ref-feed-next",budget:4096};
const open={op:"ref-feed-open"};
const follow={op:"ref-feed-sync"};
const sign={op:"ref-checkpoint"};

export const delivery:Lesson={
  id:"delivery",short:"Check a shared list",scene:"references",actors:["Laptop","Sam"],
  title:"How does Sam know the list is complete?",
  lead:"You share a photo through two albums. Then you add five field notes to Family. Sam wants a list of everything you shared.",
  intro:()=>({
    title:"Receiving a list and checking it",
    text:"If one page leaves a photo out, the photo might be on the next page. Sam needs to finish the list. Sam also needs a way to check the list against what you shared.",
    more:["What does the app keep?","It can save a list of the items it knows about. Sync calls this list a catalog. The reader asks for changes to the catalog through a feed. A subscription remembers the groups to check and where to start next."]
  }),
  steps:[
    {
      label:"Start",title:"Get just one page",prompt:"Ask the server for at most 4 KiB at a time. This small limit lets you see what happens if Sam stops partway through.",
      button:"Get the first page",
      commands:()=>[{op:"ref-open",base64:postcard(),mime:"image/png"},{op:"ref-feed-import",index:0,count:5},open,next],
      explain:({values,requests})=>{
        const g=graph(values.at(-1)!);
        expect(g.imported===5&&g.feed.pages===1&&!g.feed.complete&&!g.feed.catalog,"The first page did not leave a partial list.");
        return {
          title:"There is more to read",
          text:"Sam’s app saved the first page. It can get the groups and their keys before it gets any photos. If only a caption changes, Sam can keep using the old list. When the app has to check access again, it hides the list until all the pages arrive.",
          facts:[fact("First page",bytes(g.feed.bytes)),fact("Saved pages",g.feed.pages),fact("Items on this page",g.feed.items)],
          links:[["Follow the page request",request(requests.find(e=>e.path?.endsWith("/follow")))],["See the server records",table("reference")]],
          status:["Shared six items","More pages ready","Saved one page"]
        };
      }
    },
    {
      label:"Resume",title:"Resume from the saved page",prompt:"Reopen the subscription on Sam’s device to get the rest of the list. When the last page arrives, send a receipt for it.",
      button:"Resume and read the rest",commands:()=>[open,follow,{op:"ref-feed-ack"}],
      explain:({values})=>{
        const before=graph(values[0]),g=graph(values[2]);
        const catalog=g.feed.catalog;
        expect(before.feed.pages===1&&g.feed.complete&&catalog?.objects.length===6&&catalog.links===7&&!g.feed.verified,"The list did not include all six items and seven links.");
        return {
          title:"Six items, seven links",
          text:"The five notes each have one link, but the photo has two. Sam got the last page. Your device still needs to sign a record of the whole list so that Sam can check if anything is missing.",
          picture:{kind:"rows",columns:["Sam’s app","Result"],rows:[["Pages saved",g.feed.pages],["Albums",catalog.collections],["Items",catalog.objects.length],["Links",catalog.links],["Groups checked",catalog.verified]]},
          more:["Why send a receipt?","The receipt tells the server which part the app saved. The same receipt can arrive twice. It says how far the device got. It gives no new access to a file."],
          status:["List ready","Sent the last page","Waiting for a check"]
        };
      }
    },
    {
      label:"Check",title:"Sign the list",prompt:"Save a checkpoint for the library. Ask Sam to check the list for Family and Vacation against your signed record.",
      button:"Sign and check the list",commands:()=>[sign,follow],
      explain:({values,past})=>{
        const g=graph(values[1]);
        const before=graph(past[1].values[2]);
        expect(g.feed.verified&&g.feed.catalog?.verified===2,"Sam could not check both groups against the signed record.");
        return {
          title:"Both groups match the record",
          text:"Sam’s device knew which two groups to expect. It checked the items and links for those groups at event "+g.feed.cut+". This check says nothing about the contents of your private library outside those groups.",
          facts:[delta("Groups checked",before.feed.catalog!.verified,g.feed.catalog.verified),fact("Owner’s event",g.published),fact("Sam checked through",g.feed.cut)],
          more:["Is that the newest list?","You can always add a new item a moment later. The check describes the list at one point in its history. It cannot prove that there is no newer change."]
        };
      }
    },
    {
      label:"Update",title:"Change the photo title",prompt:"Rename the photo on your device. Let Sam read the change before you sign another checkpoint. Compare the checks before and after you sign.",
      button:"Compare both checks",
      commands:()=>[{op:"ref-title",text:"At the lake"},follow,sign,follow],
      explain:({values})=>{
        const a=graph(values[1]),b=graph(values[3]);
        expect(a.feed.catalog?.objects.some(o=>o.title==="At the lake")&&!a.feed.verified&&b.feed.verified,"Sam did not receive the new title and the new signed record.");
        return {
          title:"A new change needs a new check",
          text:"Sam got the new title first. The old checkpoint described the earlier list. Once the next checkpoint arrived, Sam could check both groups again.",
          picture:{kind:"rows",columns:["On Sam’s device","Last event","Groups checked"],rows:[["New title",a.feed.cut,a.feed.catalog?.verified??0],["New checkpoint",b.feed.cut,b.feed.catalog?.verified??0]]},
          links:[["See the records",table("reference")]]
        };
      }
    }
  ],
  takeaway:"A reader can finish all the pages before it can check the list. The owner’s signed record lets the reader check what the list covered at one point."
};
