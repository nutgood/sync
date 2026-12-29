// Bundled after the wasm-bindgen loader in a dedicated, disposable worker.
// The network, server and all clients stay here. The page only sees projections.
let lab;
let running = false;
let live = false;
let queued = Promise.resolve();

// The trace the page has not received yet, in the order it happened.
let trace = [], totals = [], dropped = 0;

function drain() {
  const part = JSON.parse(lab.drain());
  trace.push(...part.events);
  totals.push(...part.counts);
  dropped += part.dropped;
}

const changes = event => event.kind === "tx" ? event.write && event.ok
  : event.kind === "object" && (event.op === "put" || event.op === "delete");

// Find each request without a reply up to an event. The value tells if the
// request has already changed the database or the object store.
function unanswered(through) {
  const open = new Map();
  // The start of the trace is gone. Some replies may never arrive.
  if (dropped) return open;
  for (const event of trace) {
    if (event.id > through) break;
    if (event.kind === "request") open.set(event.id, false);
    else if (event.kind === "response") open.delete(event.request);
    else if (open.has(event.request) && changes(event)) open.set(event.request, true);
  }
  return open;
}
const belongs = (event, open) => open.has(event.id) || open.has(event.request);

// Take a snapshot and the events that lead up to it. A request that waits
// for a reply stays here with its own events, so the page always gets the
// request, its transactions, its reply and its counts together. Everything
// else can go ahead. Only network delays hold up a reply for long, and those
// come before the server does any work. A request that has changed the
// snapshot finishes within a few turns of the event loop.
async function collect() {
  let state, through, open;
  for (let tries = 0; ; tries++) {
    ({through, ...state} = JSON.parse(await lab.state()));
    drain();
    open = unanswered(through);
    if (![...open.values()].includes(true)) break;
    // The rows must match the snapshot, even if a request gets split.
    if (tries === 50) {open.clear(); break}
    await new Promise(resolve => setTimeout(resolve));
  }
  const events = [], rest = [];
  for (const event of trace) {
    (event.id > through || belongs(event, open) ? rest : events).push(event);
  }
  const sent = new Map(events.map(event => [event.id, event]));
  const kept = new Set(rest.map(event => event.id));
  for (const {id, through, counts} of totals) {
    const event = sent.get(id);
    if (event) event.crypto = {through, counts};
  }
  const update = {state, events, dropped};
  trace = rest;
  totals = totals.filter(total => kept.has(total.id));
  dropped = 0;
  return update;
}

async function dispatch({id, wasm, commands}) {
  running = true;
  const values = [], checkpoints = [];
  // Drain long requests on worker timer ticks too. Keep the complete event
  // stream for replay and send only the newest transfer to the topology.
  const progress = setInterval(()=>{
    if(!lab) return;
    const n=trace.length;
    drain();
    if(n!==trace.length)postMessage({progress:trace.slice(-30)});
  },80);
  try {
    if (wasm) {
      await wasm_bindgen({module_or_path: wasm});
      lab = await wasm_bindgen.Playground.create(commands[0]?.readableLogin===true);
    }
    let error;
    for (const {optional, ...command} of commands) {
      try {
        const value = JSON.parse(await lab.command(JSON.stringify(command)));
        values.push(value);
      } catch (e) {
        const message = e.message || String(e);
        // The caller can use the other results without this one.
        if (optional) values.push({error: message});
        else {
          error = message;
          break;
        }
      }
      drain();
      if (commands.length > 1) {
        const {through,devices,objects,up,now,home} = JSON.parse(await lab.state());
        checkpoints.push({through,devices,objects,up,now,home});
      }
    }
    const update = await collect();
    // Point each checkpoint at an event the page received.
    for (const mark of checkpoints) {
      mark.through = update.events.findLast(event => event.id <= mark.through)?.id ?? 0;
    }
    live=update.state.devices.some(d=>d.listening);
    postMessage({id,values,checkpoints,error,...update});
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

// Deliver unsolicited pushes while a live session is open. Also deliver a
// request that was still waiting for its reply when a command finished.
async function background(){
  if (!lab || running) return;
  drain();
  const open = unanswered(Infinity);
  if (trace.every(event => belongs(event, open))) return;
  running = true;
  try {
    const update = await collect();
    if (update.events.length) postMessage({id:0,values:[],checkpoints:[],...update});
  } catch (e) {
    postMessage({id:0,fatal:e.message||String(e)});
  } finally {running = false}
}
setInterval(()=>{
  if(lab&&!running&&(live||trace.length))queued=queued.then(background);
},180);
