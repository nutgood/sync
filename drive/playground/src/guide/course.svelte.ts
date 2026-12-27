import {tick} from "svelte";
import {Lab} from "../lab.svelte";
import type {Run} from "../model";
import type {Lesson, RecordStep, Target, Exercise} from "./lesson";
import {intro} from "./intro";
import {note} from "./first-file";
import {database} from "./database";
import {retries} from "./retries";
import {conflicts} from "./conflicts";
import {chunks} from "./chunks";
import {serverView} from "./server-view";
import {privacy} from "./privacy";
import {devices} from "./devices";
import {inside} from "./inside";
import {history as drafts} from "./history";
import {invitation} from "./invitation";
import {share} from "./share";
import {rotation} from "./rotation";
import {save} from "./save";
import {signatures} from "./signatures";
import {unlock} from "./unlock";
import {recovery} from "./recovery";
import {session} from "./session";
import {links} from "./links";
import {machines} from "./machines";
import {homes} from "./homes";
import {previews} from "./previews";
import {folders} from "./folders";
import {trash} from "./trash";

import {derivation} from "./derivation";
import {framing} from "./framing";
import {envelope} from "./envelope";

import {documents,cursors} from "./documents";

import {sqlite} from "./sqlite";

import {streams,views} from "./applications";
import {albums} from "./albums";
import {delivery} from "./delivery";
import {limits} from "./limits";

import {checkpoints} from "./checkpoints";

export const lessons:Lesson[]=[
  intro,note,folders,trash,
  database,retries,conflicts,chunks,previews,
  privacy,serverView,unlock,derivation,framing,envelope,signatures,save,session,devices,inside,recovery,homes,
  share,drafts,rotation,invitation,links,machines,
  documents,cursors,sqlite,streams,views,albums,delivery,
  limits,checkpoints];

function initial(step?:Exercise){
  return step?.field?.initial??"";
}
export class Course{
  lab=new Lab();
  which=$state(0);
  lesson=$derived(lessons[this.which]);
  following=$derived(lessons[this.which+1]);
  completed=$state.raw<string[]>([]);
  menu=$state(false);
  expanded=$state(false);
  input=$state("");
  records=$state.raw<RecordStep[]>([]);
  page=$state(0);
  step=$derived(this.lesson.steps[this.page]);
  showing=$derived(this.records[this.page-1]);
  reviewing=$derived(this.page<this.records.length);
  finished=$derived(!this.step);
  started=$state(false);
  issue=$state("");
  seed=$state.raw<Run>();
  result=$derived(this.showing?.result??(this.lab.ready&&this.seed?this.lesson.intro(this.seed.state):undefined));
  accessible=$derived(!this.lab.busy&&!this.issue&&this.lab.ready);
  focused=$derived(this.showing?.run??this.seed);
  inspecting=$derived(this.lab.ready&&(this.lab.activeRun!==this.focused||!this.lab.end));

  async start(id:string){
    this.started=true;
    this.which=Math.max(0,lessons.findIndex(l=>l.id===id));
    this.page=0;
    this.records=[];
    this.menu=false;
    this.issue="";
    this.input=initial(this.step);
    this.expanded=false;
    this.lab.guided=true;
    this.seed=undefined;
    const job=this.lab.start(this.lesson.id==="homes");
    const session=this.lab.session;
    window.scrollTo({top:0});
    await job;
    if(this.lab.session===session){
      this.lab.scene=this.lesson.scene;
      this.seed=this.lab.history[0];
    }
  }
  async act(){
    const exercise=this.step;
    if(!this.accessible||!exercise||this.reviewing)return;
    const input=this.input;
    if((exercise.field||exercise.choices)&&!input.trim())return;
    const past=this.records;
    const session=this.lab.session;
    try{
      const commands=exercise.commands({input,state:this.lab.current!,past});
      let values=await this.lab.run(exercise.button,commands,false);
      if(this.lab.session!==session)return;
      const run=this.lab.history[0];
      const denial=exercise.denial;
      if(!values&&denial&&run?.error&&run.title===exercise.button){
        const response=run.events.findLast(e=>e.kind==="response");
        if(response?.device===denial.device&&response.status===denial.status&&response.code===denial.code){
          values=[];
          this.lab.error="";
        }
      }
      if(!values)throw new Error(this.lab.error||"Sync did not finish this step.");
      const result=exercise.explain({input,state:run.state,past,values,run,requests:run.events.filter(e=>e.kind==="request")});
      this.records=[...past,{input,run,result,values}];
      this.page=this.records.length;
      this.input=initial(this.step);
      if(this.finished&&!this.completed.includes(this.lesson.id))this.completed=[...this.completed,this.lesson.id];
      this.lab.dbView="map";
      this.lab.pane="database";
      this.lab.focusKey="";
      this.lab.selectedTable="space_head";
    }catch(e){
      this.issue=e instanceof Error?e.message:String(e);
    }
  }
  // History only moves the reader. It never repeats a command or rewinds
  // the worker. The next command always starts at the latest completed step.
  review(page:number){
    if(this.lab.busy||page<0||page>this.records.length)return;
    this.page=page;
    this.focus();
  }
  focus(){
    const i=this.lab.history.findIndex(r=>r===this.focused);
    if(i>=0)this.lab.show(i);
  }
  async inspect(target:Target){
    this.focus();
    const lab=this.lab;
    switch(target.pane){
      case "calls":lab.calls(target.op);break;
      case "keys":lab.keys(target.space,target.view,target.seq);break;
      case "changes":lab.changes(target.event);break;
      case "database":lab.inspect(target.table,target.key);break;
      case "objects":lab.objectKey=target.key??"";lab.pane="objects";break;
      case "traffic":
        if(target.event)lab.locate(target.event);
        else lab.pane="traffic";
        break;
      default:lab.pane=target.pane;
    }
    this.expanded=true;
    await tick();
    document.getElementById("inspector")?.scrollIntoView({block:"start"});
  }
}
