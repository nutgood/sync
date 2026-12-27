import {readFileSync} from "node:fs";
import {deflateRawSync} from "node:zlib";

// Include the actual definitions from this checkout. No request for source
// leaves the browser, even when a reader opens the standalone HTML file.
const root=new URL("../../",import.meta.url);
const read=(file:string)=>readFileSync(new URL(file,root),"utf8");
// The registry marks each key derivation with "Mode K". Make a new
// purpose an explicit addition to the guide when the library grows.
export const derivations=[...read("crates/fsync-crypto/src/ctx.rs").matchAll(
  /^\/\/\/ .*Mode K\b.*\npub const (\w+): &str = "([^"]+)";/gm
)].map(m=>({name:m[1],context:m[2]}));
const reference=read("docs/impl/api-coverage.md");
const protocol=read("PROTOCOL.md");
const files=Object.fromEntries([...reference.matchAll(/^\[([^\]]+)\]: \.\.\/\.\.\/(crates\/[^\s#]+\.rs)$/gm)].map(m=>[m[1],m[2]]));
const lines=new Map<string,string[]>();
type Source={path:string;line:number;body:string;name:string};
const entries=new Map<string,number>();
const snippets:Source[]=[];
const index:Record<string,[string,number][]>=Object.create(null);

function include(group:string,role:string,path:string,name:string){
  const key=path+"#"+name;
  let id=entries.get(key);
  if(id===undefined){
    if(!path?.startsWith("crates/")||!/^\w+$/.test(name))throw Error("Invalid source for "+key);
    if(!lines.has(path))lines.set(path,read(path).split("\n"));
    const src=lines.get(path)!;
    // The workspace uses rustfmt. A definition ends with a closing brace
    // at its opening indentation. Reject a missing or incomplete snippet.
    const start=new RegExp("^( *)(?:pub(?:\\([^()]+\\))? )?(?:async )?fn "+name+"\\b");
    const first=src.findIndex(l=>start.test(l));
    if(first<0)throw Error("Update source index. No function "+key);
    const indent=src[first].match(start)![1];
    const last=src.findIndex((l,i)=>i>first&&l===indent+"}");
    if(last<0||last-first>500)throw Error("Incomplete Rust example "+key);
    const body=src.slice(first,last+1).map(l=>l.slice(indent.length)).join("\n");
    id=snippets.push({path,line:first+1,body,name})-1;
    entries.set(key,id);
  }
  (index[group]??=[]).push([role,id]);
}
const http=(module:string)=>"crates/fsync-server/src/http/"+module+".rs";
const client=(module:string)=>"crates/fsync-client/src/"+module+".rs";
function roleFor(call:string,fn:string){
  if(fn==="SessionManager::open")return files.session;
  if(call.endsWith("/realtime"))return files.rtclient;
  return files.api;
}

export const calls=reference.split("\n").filter(l=>/^\| `(?:POST|GET|PUT|DELETE) /.test(l)).map(row=>{
  const [,route,clientNames,handler]=row.split("|").map(s=>s.trim());
  const call=route.slice(1,-1);
  const hit=handler.match(/^\[`(\w+)::(\w+)`\]\[(\w+)\]$/);
  if(!hit||!files[hit[3]])throw Error("Update the API source index for "+handler);
  const names=clientNames.split(", ").map(s=>s.slice(1,-1));
  for(const fn of names)include(call,"Client",roleFor(call,fn),fn.split("::").at(-1)!);
  if(call.endsWith("/realtime")){
    // In the browser an in-memory socket takes the place of the HTTP upgrade.
    include(call,"Server",files.rtsrv,"connect");
    include(call,"Server",files.rtsrv,"handshake");
    include(call,"Native server",files.rtsrv,hit[2]);
  }else include(call,"Server",files[hit[3]],hit[2]);
  return [call,names.join(", ")];
});
if(calls.length!==40)throw Error("Update the playground for the new API reference");

const endpointTable=protocol.split("### Endpoints\n")[1].split("### Delivery and coverage")[0];
export const extensions=[
  ["POST /v1/spaces/{space_id}/manifests/edges","Space::put_many","Save the lists of parts for several files at once."],
  ["POST /v1/spaces/{space_id}/chunks/read-batch","Node::read_all","Read parts of several small files in one request."],
  ...endpointTable.split("\n").filter(l=>/^\| `[a-z-]+` \|/.test(l)&&l.includes("→")).map(l=>{
    const [,route,types,purpose]=l.split("|").map(s=>s.trim());
    return ["POST /v1/references/"+route.slice(1,-1),types.slice(1,-1),purpose];
  })
];
if(extensions.length!==19)throw Error("Update the playground for the optional Sync APIs");
for(const [i,[call]] of extensions.entries()){
  const suffix=call.split("/").at(-1)!;
  if(i<2){
    include(call,"Client",files.api,i?"chunks_read_batch":"edge_batch");
    include(call,"Server",files.storage,i?"read_batch":"edge_batch");
  }else{
    const [src,fn]=suffix==="fetch"?["media","container"]:suffix==="locate"?["mod","locate_enrollment"]:["mod","request"];
    include(call,"Client",client("references/"+src),fn);
    include(call,"Server",http("references"),suffix.replaceAll("-","_"));
  }
}

// An app can also use these calls on the same server. They are separate
// from the 40 routes and the two sets of extensions above.
const appHandlers=[
  ["GET /v1/me/sign-in/{namespace}","sign_in_options","accounts","sign_in_options"],
  ["POST /v1/me/plaintext","plaintext_access","accounts","plaintext"],
  ["GET /v1/me/homes/{namespace}","home_settings","spaces","home"],
  ["POST /v1/me/homes","space_create","spaces","create_home"],
  ["PUT /v1/me/homes/{namespace}","adopt_home","spaces","adopt"],
  ["POST /v1/spaces/{space_id}/trash/log","log_append","log","discard"],
  ["POST /v1/spaces/{space_id}/derived/{tag}/{version}/{slot}/log","log_append","log","attach"]
];
export const appCalls=appHandlers.map(([call,fn,module,handler])=>{
  include(call,"Client",files.api,fn);
  include(call,"Server",http(module),handler);
  return [call,fn];
});

function code(group:string,role:string,module:string,names:string){
  const [crate,...path]=module.split("/");
  for(const fn of names.split(" "))include(group,role,"crates/fsync-"+crate+"/src/"+path.join("/")+".rs",fn);
}
code("POST /v1/spaces/{space_id}/log","Server","server/domain/commit","append commit_batch_tx");
code("POST /v1/spaces/{space_id}/log","Protocol","proto/log","verify_batch_static next_head");
code("POST /v1/sessions/{session_id}/prove","Protocol","crypto/session","verify_session session_key");
code("GET /v1/realtime","Protocol","crypto/session","connect_mac");
code("authentication","Protocol","crypto/session","body sign_session session_key request_mac_input request_mac timestamp_in_window connect_mac");
code("counter","Demo","playground/trace","measured");
code("counter","Crypto","crypto/meter","during count");
code("encryption","Crypto","crypto/aead","seal open seal_raw open_raw random_nonce");
code("pin","Client","client/pins","pin_node pin pin_status");
code("rotation","Client","client/membership/mod","set_role remove_member_checked");
code("rotation","Client","client/keyring/change","push_epoch");
code("labels","Crypto","crypto/space","node_tag view_name_tag tree_state_key tree_boundary_key tree_locality");
code("reuse","Crypto","crypto/space","chunk_mac chunk_key chunker_hash_key_a chunker_hash_key_b chunker_aes_key");
code("primitives","Crypto","crypto/hash","hash mac kdf kdf_xof_bytes");
code("key-agreement","Crypto","crypto/kem","encapsulate encaps_inner decapsulate combiner");
code("keys","Crypto","crypto/space","op_key file_key_wrap_key meta_key history_key view_key live_root checkpoint_key");
code("wrapping","Crypto","crypto/wrap","kem_wrap wrap_key finish_kem_wrap kem_unwrap sym_wrap sym_wrap_inner sym_unwrap");
code("file-parts","Crypto","crypto/space","chunk_mac chunk_key node_tag");
code("file-parts","Crypto","crypto/chunk","manifest_root_key manifest_sub_key chunk_id");
code("file-parts","Crypto","crypto/stream","segment_nonce seal");
code("encrypted-changes","Protocol","proto/op","seal_op seal_with open_op");
code("envelope","Protocol","proto/op","encode_fields ad pad_payload padding_for seal_with open_op decode_plaintext_op");
code("envelope","Demo","playground/envelopes","op_layout");
code("hashes","Protocol","proto/log","merkle_leaf merkle_root signed_body next_head verify_batch_static");
code("hashes","Demo","playground/envelopes","verify_saved_change");
code("generation","Crypto","crypto/kem","from_seed encaps_inner");
code("generation","Crypto","crypto/sig","from_seed");
code("generation","Crypto","crypto/p384util","p384_scalar");
code("signatures","Crypto","crypto/sig","verify sign sign_with_rnd protocol_ph");
code("documents","Client","client/document/mod","edit_at restore");
code("documents","Client","client/document/text","edit_text_at");
code("documents","Document","document/lib","edit apply apply_edit");
code("tags","Client","client/document/tags","tag at_tag");
code("previews","Client","client/streams","derivative_stream replace_derivative latest");
code("previews","Drive","web/drive/previews","preview");
code("feed","Client","client/references/feed","subscribe follow coverage acknowledge");
code("feed","Client","client/references/checkpoint","checkpoint");
code("albums","Client","client/references/publisher","collection link unlink grant revoke trash restore");
code("albums","Client","client/references/reader","read");
code("albums","Client","client/references/media","read_range");
code("albums","Demo","playground/references","open_library");
code("streams","Client","client/streams","register_type append state compact read");
code("streams","Demo","playground/application","amount reduce");
code("views","Client","client/views/mod","define_view query");
code("views","Client","client/views/published","publish");
code("views","Demo","playground/application","index query");
code("fields","Client","client/metadata/mod","get set");
code("fields","Client","client/blobs","put get");
code("client","Client","client/lib","open flush put_many");
code("outbox","Client","client/outbox","flush_space flush_locked reconciled unblock_all");
code("quota","Server","server/domain/quota","reserve reserve_tx");
code("quota","Client","client/lib","retry_blocked");
code("checkpoint","Client","client/checkpoint","checkpoint_request verify_entry load_base open_root");
code("tree","Tree","prolly/build","push finish");
code("truncation","Server","server/workers/storage/truncation","truncation_point truncate_space");
code("cleanup","Server","server/workers/storage/retention","run_retention");
code("cleanup","Server","server/workers/storage/sweep","sweep_chunks");
code("chunking","Files","chunk/chunker","chunk_lengths");
code("framing","Files","chunk/container","seal container_len frame_len shape segments_for");
code("framing","Crypto","crypto/pad","padme");
code("framing","Crypto","crypto/stream","segment_nonce seal open_segment");
code("padding","Protocol","proto/op","padding_for pad_payload");
code("padding","Crypto","crypto/pad","padme");
code("manifest","Files","chunk/manifest","seal_root open_root");
code("sqlite","SQLite","sqlite/lib","open query batch transaction commit refresh resolve");
code("sql-history","SQLite","sqlite/history","at");
code("sqlite","Demo","playground/sql","sql");
code("selections","Client","client/live/cursor","update encode read decode");
code("live","Crypto","crypto/live","enc_key mac_key seal open verify_mac");
code("recovery","Crypto","crypto/master","to_display_string signing_key_pair kem_key_pair signing_seed kem_seed seal_blob open_blob");
code("links","Crypto","crypto/link","kem_key_pair sig_key_pair bearer bearer_hash");
code("services","Client","client/machine","prepare_machine register revoke");
code("trash","Client","client/trash","preview_trash discard_trash");
code("invitation","Client","client/invites","create build_acceptance check complete finish");
code("invite-secret","Crypto","crypto/invite","mac_key acceptance_mac verify_acceptance_mac");
code("invite-secret","Client","client/invites","secret_wraps unwrap_k_inv");
code("safety","Crypto","crypto/ids","safety_number safety_digits");
code("safety","Client","client/invites","recipient_account checked_acceptance check");
code("home","Client","client/home","home_settings home");

export const sources={
  index,
  // A reader who never opens the source browser need not parse all the Rust.
  data:deflateRawSync(JSON.stringify(snippets),{level:9}).toString("base64")
};
