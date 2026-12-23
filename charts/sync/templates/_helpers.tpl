{{- define "sync.name" -}}
{{- default .Chart.Name .Values.nameOverride | trunc 46 | trimSuffix "-" -}}
{{- end -}}

{{- define "sync.fullname" -}}
{{- $name := include "sync.name" . -}}
{{- $release := .Release.Name -}}
{{- if not (hasSuffix $name $release) -}}
  {{- $release = printf "%s-%s" $release $name -}}
{{- end -}}
{{- default $release .Values.fullnameOverride | trunc 46 | trimSuffix "-" -}}
{{- end -}}

{{- define "sync.database" -}}
{{- printf "%s-db" (include "sync.fullname" .) -}}
{{- end -}}

{{- define "sync.selectorLabels" -}}
app.kubernetes.io/name: {{ include "sync.name" . }}
app.kubernetes.io/instance: {{ .Release.Name }}
app.kubernetes.io/component: drive
{{- end -}}

{{- define "sync.labels" -}}
helm.sh/chart: {{ printf "%s-%s" .Chart.Name .Chart.Version | replace "+" "_" }}
app.kubernetes.io/version: {{ .Chart.AppVersion | quote }}
app.kubernetes.io/managed-by: {{ .Release.Service }}
app.kubernetes.io/part-of: sync
{{- end -}}

{{- define "sync.image" -}}
{{- if .Values.image.digest -}}
{{ printf "%s@%s" .Values.image.repository .Values.image.digest }}
{{- else -}}
{{ printf "%s:%s" .Values.image.repository .Values.image.tag }}
{{- end -}}
{{- end -}}

{{- define "sync.hostname" -}}
{{- (urlParse .Values.publicUrl).hostname -}}
{{- end -}}

{{- define "sync.security" -}}
allowPrivilegeEscalation: false
readOnlyRootFilesystem: true
capabilities:
  drop: ["ALL"]
{{- end -}}

{{- define "sync.podSecurity" -}}
runAsNonRoot: true
runAsUser: 10001
runAsGroup: 10001
fsGroup: 10001
fsGroupChangePolicy: OnRootMismatch
seccompProfile:
  type: RuntimeDefault
{{- end -}}

{{/* Only project the named key. In particular, never mount the CNPG CA signing key. */}}
{{- define "sync.secretVolume" -}}
- name: {{ .name }}
  secret:
    secretName: {{ .secret | quote }}
    defaultMode: 0440
    items:
      - key: {{ .key | quote }}
        path: {{ .file }}
{{- end -}}

{{- define "sync.validate" -}}
{{- $v := .Values -}}
{{- if not (regexMatch "^[a-z]" (include "sync.fullname" .)) -}}
{{ fail "Use a release name or fullnameOverride beginning with a letter" }}
{{- end -}}
{{- $port := trimPrefix ":" (regexFind ":[0-9]+$" $v.publicUrl) -}}
{{- if gt (int $port) 65535 -}}
{{ fail "Invalid publicUrl port" }}
{{- end -}}
{{- range $label, $value := $v.podLabels -}}
{{- if has $label (list "app.kubernetes.io/name" "app.kubernetes.io/instance" "app.kubernetes.io/component" "sync-serving") -}}
{{ fail (printf "podLabels cannot override %s" $label) }}
{{- end -}}
{{- end -}}
{{- if hasKey $v.persistence.annotations "helm.sh/resource-policy" -}}
{{ fail "Use persistence.retain to control volume retention" }}
{{- end -}}
{{- if and $v.persistence.requireNfs (eq $v.database.mode "sqlite") -}}
{{ fail "NFS requires PostgreSQL metadata" }}
{{- end -}}
{{- $a := $v.admin.oidc -}}
{{- if and $v.admin.enabled (not (or $v.admin.keyLogin $a.enabled)) -}}
{{ fail "Enable an administrator key or admin OIDC, or set admin.enabled=false" }}
{{- end -}}
{{- if $a.enabled -}}
{{- if not (and $v.admin.enabled (or $a.subjects $a.groups)) -}}
{{ fail "Admin OIDC requires admin.enabled and at least one subject or group" }}
{{- end -}}
{{- if $a.useDrive -}}
{{- if or (not $v.oidc.enabled) $a.clientId $a.issuer $a.existingSecret $a.caSecret -}}
{{ fail "admin.oidc.useDrive requires enabled Drive OIDC without separate admin credentials" }}
{{- end -}}
{{- else if or (not $a.clientId) (not (regexMatch "^https://[^/[:space:]@?#]+(/[^[:space:]?#]*)?$" $a.issuer)) -}}
{{ fail "Admin OIDC requires a clientId and HTTPS issuer, or useDrive" }}
{{- end -}}
{{- range $name := concat $a.subjects $a.groups -}}
{{- if or (eq $name "*") (ne $name (trim $name)) -}}{{ fail "Supply exact admin names without wildcards or surrounding whitespace" }}{{- end -}}
{{- end -}}
{{- end -}}
{{- if and (not $v.oidc.enabled) (not $v.oidc.localLogin) -}}
{{ fail "Enable OIDC before turning off local sign-in" }}
{{- end -}}
{{- if $v.oidc.enabled -}}
{{- if or (not $v.oidc.clientId) (not (regexMatch "^https://[^/[:space:]@?#]+(/[^[:space:]?#]*)?$" $v.oidc.issuer)) -}}
{{ fail "OIDC requires a clientId and an HTTPS issuer" }}
{{- end -}}
{{- if or (has $v.oidc.clientId $v.oidc.syncClientIds) (has "drive-web" $v.oidc.syncClientIds) -}}
{{ fail "Trusted Sync clients must have their own client IDs" }}
{{- end -}}
{{- end -}}
{{- if and (eq $v.database.mode "external") (not $v.database.external.existingSecret) -}}
{{ fail "Set database.external.existingSecret when connecting to an external database" }}
{{- end -}}
{{- if and (eq $v.database.mode "cnpg") $v.database.cnpg.scheduledBackup -}}
{{- if or (not $v.database.cnpg.scheduledBackup.schedule) (not $v.database.cnpg.scheduledBackup.method) -}}
{{ fail "Scheduled backups require a schedule and backup method" }}
{{- end -}}
{{- end -}}
{{- if or $v.ingress.enabled $v.httpRoute.enabled -}}
{{- if not (hasPrefix "https://" $v.publicUrl) -}}
{{ fail "Use an HTTPS publicUrl when enabling routing" }}
{{- end -}}
{{- if and $v.ingress.enabled $v.httpRoute.enabled -}}
{{ fail "Choose either ingress or httpRoute" }}
{{- end -}}
{{- if and $v.httpRoute.enabled (not $v.httpRoute.parentRefs) -}}
{{ fail "Set httpRoute.parentRefs to your HTTPS Gateway listener" }}
{{- end -}}
{{- end -}}
{{- if and $v.networkPolicy.enabled (not $v.networkPolicy.ingressFrom) -}}
{{ fail "Set networkPolicy.ingressFrom to the clients or gateways that should reach Drive" }}
{{- end -}}
{{- end -}}
