// The Rust code to offer at each step of a lesson. A lesson can have one
// topic for all steps. The build rejects a topic without any source.
export const sourcesByStep:Record<string,string[]>={
  trash:["trash"],homes:["home","POST /v1/me/homes","POST /v1/me/plaintext"],
  "key-jobs":["primitives","keys","reuse","reuse","file-parts"],
  padding:["framing","padding","framing","framing"],
  envelope:["envelope","envelope","encryption","labels"],
  "server-view":["labels","labels","labels","POST /v1/spaces/{space_id}/chunks/read","pin"],
  encryption:["keys","encrypted-changes","file-parts","signatures"],
  signatures:["signatures","POST /v1/spaces/{space_id}/log","hashes","signatures","hashes"],
  "one-save":["counter","manifest","signatures","keys","file-parts"],
  sessions:["authentication","POST /v1/sessions/{session_id}/prove","authentication","GET /v1/realtime"],
  "file-keys":["key-agreement","wrapping","keys","encrypted-changes","file-parts"],
  "old-drafts":["wrapping","POST /v1/invites/{invite_id}/accept","file-parts","wrapping","keys"],
  sharing:["POST /v1/keyring","POST /v1/spaces/{space_id}/invites/{invite_id}/send","POST /v1/invites/{invite_id}/accept","keys","POST /v1/keyring"],
  "inside-a-key":["key-agreement","key-agreement","wrapping","signatures","wrapping"],
  "check-an-invite":["invitation","invite-secret","safety","invitation"],
  removal:["rotation","POST /v1/keyring","file-parts","rotation","rotation","reuse"],
  pairing:["keys","authentication","POST /v1/enrollments","wrapping","POST /v1/accounts/{account_id}/chain"],
  "large-files":["file-parts","POST /v1/spaces/{space_id}/manifests/edges","POST /v1/spaces/{space_id}/chunks/read","file-parts"],
  previews:["previews","POST /v1/spaces/{space_id}/derived/{tag}/{version}/{slot}/log","previews","previews","previews"],
  delivery:["feed"],albums:["albums"],streams:["streams"],views:["views","views","fields","views","views"],
  limits:["quota","quota","quota","POST /v1/spaces/{space_id}/reservations","outbox"],
  checkpoints:["tree","checkpoint","checkpoint","truncation","truncation","checkpoint"],
  sqlite:["sqlite","sqlite","sqlite","sqlite","sqlite","sql-history"],
  documents:["documents","documents","documents","documents","tags"],
  cursors:["selections","selections","live","hashes"],
  recovery:["recovery"],services:["services"],links:["links"]
};
