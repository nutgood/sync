{{/* One S3 profile per installation. Keep cloud access off the web pods. */}}
{{- define "sync.validateStorage" -}}
{{- $v := .Values -}}
{{- $c := $v.cluster -}}
{{- $s := $v.s3 -}}
{{- $db := $v.database -}}
{{- if and (not $c.enabled) (gt (int $c.replicas) 1) -}}
{{ fail "More than one API requires cluster.enabled=true" }}
{{- end -}}
{{- if and $c.enabled (not $s.enabled) -}}
{{ fail "Cluster mode requires shared S3 storage" }}
{{- end -}}
{{- if and $c.enabled (le (int $v.terminationGracePeriodSeconds) (int $c.drainSeconds)) -}}
{{ fail "terminationGracePeriodSeconds must leave time to finish requests after cluster.drainSeconds" }}
{{- end -}}
{{- if and (eq $db.mode "sqlite") (or $s.enabled (gt (int $db.partitions) 0)) -}}
{{ fail "SQLite does not support S3 or database.partitions" }}
{{- end -}}
{{- $f := $db.foundationdb -}}
{{- if eq $db.mode "foundationdb" -}}
{{- if or (not $s.enabled) $db.external.existingSecret $db.external.caSecret (ne (int $db.partitions) 0) -}}
{{ fail "FoundationDB requires S3, no PostgreSQL credentials and database.partitions=0" }}
{{- end -}}
{{- if or (not $f.existingSecret) (not $f.prefix) -}}
{{ fail "Set database.foundationdb.existingSecret and a dedicated database.foundationdb.prefix" }}
{{- end -}}
{{- if eq $f.allowPlaintext (not (empty $f.tlsSecret)) -}}
{{ fail "Set database.foundationdb.tlsSecret for TLS or allowPlaintext for an isolated test cluster" }}
{{- end -}}
{{- if gt (int $c.replicas) 128 -}}
{{ fail "One FoundationDB deployment supports up to 128 admitted replicas" }}
{{- end -}}
{{- else if or $f.prefix $f.existingSecret $f.tlsSecret $f.allowPlaintext -}}
{{ fail "Set database.mode=foundationdb to use its connection settings" }}
{{- end -}}
{{- if eq $db.mode "cnpg" -}}
{{- $params := $db.cnpg.parameters | default dict -}}
{{- $copies := mul (int $c.replicas) (ternary 2 1 (and $c.enabled $c.rollingUpdate)) -}}
{{- $sessions := ternary 2 1 $c.enabled -}}
{{- $minimum := add 10 (mul $copies (add $db.poolSize $sessions)) -}}
{{- if lt (int (default "100" $params.max_connections)) $minimum -}}
{{ fail (printf "Set database.cnpg.parameters.max_connections to at least %d as a string, including terminating replicas and 10 spare connections, or reduce poolSize" $minimum) }}
{{- end -}}
{{- end -}}
{{- if $s.enabled -}}
{{- if or $v.persistence.requireNfs $v.persistence.existingClaim -}}
{{ fail "S3 replaces the object PVC. Remove persistence.existingClaim and persistence.requireNfs" }}
{{- end -}}
{{- if and $v.admin.enabled $v.admin.keyLogin (not $v.admin.existingSecret) -}}
{{ fail "For S3 use a stable admin.existingSecret or admin OIDC with admin.keyLogin=false" }}
{{- end -}}
{{- if or (lt (len $s.bucket) 3) (regexMatch "^[0-9]+([.][0-9]+){3}$" $s.bucket) (regexMatch "(^|/)[.]{1,2}(/|$)" $s.prefix) -}}
{{ fail "Provide a valid S3 bucket and a dedicated prefix without . or .. segments" }}
{{- end -}}
{{- if ge (include "sync.spoolBytes" $v.uploads.spoolSize | int64) (sub 9223372036854775807 268435456) -}}
{{ fail "S3 scratch space exceeds the maximum supported size" }}
{{- end -}}
{{- if eq $s.auth "files" -}}
{{- if or (not $s.existingSecret) $s.roleArn $s.serviceAccountName -}}
{{ fail "s3.auth=files requires s3.existingSecret without a role or service account" }}
{{- end -}}
{{- if or (eq $s.accessKeyIdKey $s.secretAccessKeyKey) (has $s.sessionTokenKey (list $s.accessKeyIdKey $s.secretAccessKeyKey)) -}}
{{ fail "S3 credentials must use distinct Secret keys" }}
{{- end -}}
{{- else if or (not $s.roleArn) (not $s.serviceAccountName) $s.existingSecret $s.sessionTokenKey -}}
{{ fail "s3.auth=web-identity requires s3.roleArn and s3.serviceAccountName without file credentials" }}
{{- end -}}
{{- else if or $s.bucket $s.endpoint $s.existingSecret $s.roleArn $s.serviceAccountName $s.caSecret $s.sessionTokenKey -}}
{{ fail "Set s3.enabled=true to use S3 settings" }}
{{- end -}}
{{- end -}}

{{- define "sync.s3Env" -}}
- name: FSYNC_S3_BUCKET
  value: {{ .bucket | quote }}
- name: FSYNC_S3_PREFIX
  value: {{ .prefix | quote }}
- name: FSYNC_S3_REGION
  value: {{ .region | quote }}
- name: FSYNC_S3_AUTH
  value: {{ .auth | quote }}
- name: FSYNC_S3_MAX_REQUESTS
  value: {{ .maxRequests | quote }}
- name: FSYNC_S3_BULK_DELETE
  value: {{ .bulkDelete | quote }}
{{- with .endpoint }}
- name: FSYNC_S3_ENDPOINT
  value: {{ . | quote }}
{{- end }}
{{- if .caSecret }}
- name: FSYNC_S3_CA_FILE
  value: /run/credentials/s3-ca/ca.crt
{{- end }}
{{- if eq .auth "web-identity" }}
- name: FSYNC_S3_ROLE_ARN
  value: {{ .roleArn | quote }}
- name: FSYNC_S3_WEB_IDENTITY_TOKEN_FILE
  value: /run/credentials/s3/token
{{- else }}
- name: FSYNC_S3_ACCESS_KEY_ID_FILE
  value: /run/credentials/s3/access-key-id
- name: FSYNC_S3_SECRET_ACCESS_KEY_FILE
  value: /run/credentials/s3/secret-access-key
{{- if .sessionTokenKey }}
- name: FSYNC_S3_SESSION_TOKEN_FILE
  value: /run/credentials/s3/session-token
{{- end }}
{{- end }}
{{- end -}}

{{- define "sync.s3Volumes" -}}
- name: s3
  {{- if eq .auth "web-identity" }}
  projected:
    defaultMode: 0440
    sources:
      - serviceAccountToken:
          audience: {{ .audience | quote }}
          expirationSeconds: 3600
          path: token
  {{- else }}
  secret:
    secretName: {{ .existingSecret | quote }}
    defaultMode: 0440
    items:
      - key: {{ .accessKeyIdKey | quote }}
        path: access-key-id
      - key: {{ .secretAccessKeyKey | quote }}
        path: secret-access-key
      {{- with .sessionTokenKey }}
      - key: {{ . | quote }}
        path: session-token
      {{- end }}
  {{- end }}
{{- if .caSecret }}
{{ include "sync.secretVolume" (dict "name" "s3-ca" "secret" .caSecret "key" .caKey "file" "ca.crt") }}
{{- end }}
{{- end -}}

{{/* Allow 128 MiB in the data volume for non-payload files. Reserve a
     further 128 MiB for /tmp and logs unless the operator sized it. */}}
{{- define "sync.apiResources" -}}
{{- $resources := deepCopy (default dict .Values.resources) -}}
{{- if .Values.s3.enabled -}}
{{- $requests := default dict $resources.requests -}}
{{- if not (hasKey $requests "ephemeral-storage") -}}
{{- $_ := set $requests "ephemeral-storage" (add (include "sync.spoolBytes" .Values.uploads.spoolSize) 268435456 | toString) -}}
{{- $_ := set $resources "requests" $requests -}}
{{- end -}}
{{- end -}}
{{- toYaml $resources -}}
{{- end -}}
