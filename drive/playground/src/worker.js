// Bundled after the wasm-bindgen loader in a dedicated, disposable worker.
// The network, server and all clients stay here. The page only sees projections.
let lab;
let running = false;
let live = false;
let queued = Promise.resolve();

// A request can outlive one progress message. Match its final counts to
// the original event even when we first saw that event in an earlier drain.
function attachCounts(events, totals) {
  const byId = new Map(events.map(event => [event.id, event]));
  for (const {id, through, counts} of totals) {
    const event = byId.get(id);
    if (event) event.crypto = {through, counts};
  }
}

async function dispatch({id, wasm, commands}) {
  running = true;
  const events = [], values = [], checkpoints = [], totals = [];
  let dropped = 0;
  function drain() {
    const part = JSON.parse(lab.drain());
    events.push(...part.events);
    totals.push(...part.counts);
    dropped += part.dropped;
  }
  // Drain long requests on worker timer ticks too. Keep the complete event
  // stream for replay and send only the newest transfer to the topology.
  const progress = setInterval(()=>{
    if(!lab) return;
    const n=events.length;
    drain();
    if(n!==events.length)postMessage({progress:events.slice(-30)});
  },80);
  try {
    if (wasm) {
      await wasm_bindgen({module_or_path: wasm});
      lab = await wasm_bindgen.Playground.create(commands[0]?.readableLogin===true);
    }
    let error;
    for (const command of commands) {
      try {
        const value = JSON.parse(await lab.command(JSON.stringify(command)));
        values.push(value);
      } catch (e) {
        error = e.message || String(e);
        break;
      }
      drain();
      if (commands.length > 1) {
        const {devices,objects,up,now,home} = JSON.parse(await lab.state());
        checkpoints.push({through: events.at(-1)?.id ?? 0,devices,objects,up,now,home});
      }
    }
    const state = JSON.parse(await lab.state());
    drain();
    attachCounts(events, totals);
    live=state.devices.some(d=>d.listening);
    postMessage({id,values,state,events,checkpoints,dropped,error});
  } catch (e) {
    postMessage({id,fatal:e.message||String(e)});
  } finally {
    clearInterval(progress);
    running = false;
  }
}

self.onmessage = event => {
  const {id,query}=event.data;
  if(query){
    try{postMessage({id,query:JSON.parse(lab.query(query))})}
    catch(e){postMessage({id,query:{error:e.message||String(e)}})}
    return;
  }
  queued = queued.then(()=>dispatch(event.data));
};

// Deliver unsolicited pushes while a live session is open. A foreground
// command drains its own trace, so this cannot split a transaction in two.
async function background(){
  if (!lab || running || !live) return;
  const {events,dropped,counts} = JSON.parse(lab.drain());
  attachCounts(events, counts);
  if (!events.length) return;
  running = true;
  try {
    const state = JSON.parse(await lab.state());
    postMessage({id:0,events,state,dropped,values:[],checkpoints:[]});
  } catch (e) {
    postMessage({id:0,fatal:e.message||String(e)});
  } finally {running = false}
}
setInterval(()=>{
  if(lab&&!running&&live)queued=queued.then(background);
},180);
