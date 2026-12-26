{{- define "sync.validateSpaces" -}}
{{- $v := .Values -}}
{{- $s := $v.spaces -}}
{{- if or (and (eq $s.home "e2ee") (not $s.allowE2ee)) (and (eq $s.home "plaintext") (not $s.allowPlaintext)) -}}
{{ fail "Select a spaces.home profile that is enabled for creation" }}
{{- end -}}
{{- if and $s.plaintextLogin (not (and $s.allowPlaintext $v.oidc.enabled)) -}}
{{ fail "spaces.plaintextLogin requires spaces.allowPlaintext and oidc.enabled" }}
{{- end -}}
{{- if and (not $s.existingSecret) (or $s.credentialKeys $s.mounts) -}}
{{ fail "Set spaces.existingSecret to a dedicated Secret containing pools.toml" }}
{{- end -}}
{{- if has "pools.toml" $s.credentialKeys -}}
{{ fail "The chart already mounts pools.toml" }}
{{- end -}}
{{- $claims := list (default (printf "%s-data" (include "sync.fullname" .)) $v.persistence.existingClaim) $v.web.office.existingClaim -}}
{{- if $v.filesystem.enabled -}}
{{- $claims = concat $claims (list $v.filesystem.rootClaim $v.filesystem.indexClaim) -}}
{{- end -}}
{{- $names := list -}}
{{- range $s.mounts -}}
{{- if or (has .name $names) (has .claim $claims) -}}
{{ fail "Use distinct mount names and dedicated claims for each named pool, data, Office and legacy library" }}
{{- end -}}
{{- $claims = append $claims .claim -}}
{{- $names = append $names .name -}}
{{- end -}}
{{- end -}}

{{- define "sync.spacesEnv" -}}
{{- if has .sharedReferences (list "index" "grants") }}
- name: FSYNC_SHARED_REFS
  value: "true"
{{- if eq .sharedReferences "grants" }}
- name: FSYNC_SHARED_REF_GRANTS
  value: "true"
{{- end }}
{{- end }}
{{- if .allowPlaintext }}
- name: FSYNC_ALLOW_E2EE
  value: {{ .allowE2ee | quote }}
- name: FSYNC_ALLOW_PLAINTEXT
  value: {{ .allowPlaintext | quote }}
- name: FSYNC_HOME_CONFIDENTIALITY
  value: {{ .home | quote }}
- name: FSYNC_PLAINTEXT_LOGIN
  value: {{ .plaintextLogin | quote }}
{{- end }}
{{- if .existingSecret }}
- name: FSYNC_STORAGE_FILE
  value: /run/credentials/pools/pools.toml
{{- end }}
{{- end -}}
