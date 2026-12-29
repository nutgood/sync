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
{{- include "sync.containerImage" .Values.image -}}
{{- end -}}

{{- define "sync.containerImage" -}}
{{- if .digest -}}
{{ printf "%s@%s" .repository .digest }}
{{- else -}}
{{ printf "%s:%s" .repository .tag }}
{{- end -}}
{{- end -}}

{{- define "sync.webSelector" -}}
app.kubernetes.io/name: {{ include "sync.name" . }}
app.kubernetes.io/instance: {{ .Release.Name }}
app.kubernetes.io/component: web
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

{{- define "sync.spoolBytes" -}}
{{- $units := dict "B" 1 "KiB" 1024 "MiB" 1048576 "GiB" 1073741824 "TiB" 1099511627776 -}}
{{- $amount := int64 (regexFind "^[0-9]+" .) -}}
{{- $unit := index $units (regexFind "[A-Za-z]+$" .) -}}
{{- if or (not $unit) (gt $amount (div 9223372036854775807 $unit)) -}}
{{ fail "uploads.spoolSize is invalid or too large" }}
{{- end -}}
{{- mul $amount $unit -}}
{{- end -}}

{{/* Fit the server's drain into the grace period, so raising the latter is enough.
     Never reject a grace period that an earlier chart accepted. */}}
{{- define "sync.shutdownTimeout" -}}
{{- $v := .Values -}}
{{- $available := int $v.terminationGracePeriodSeconds -}}
{{- if $v.cluster.enabled -}}
{{- $available = sub $available (int $v.cluster.drainSeconds) -}}
{{- end -}}
{{- $limit := int (default 0 $v.shutdownTimeoutSeconds) -}}
{{- if and $limit (gt (add $limit 10) $available) -}}
{{ fail (printf "terminationGracePeriodSeconds must be at least %d to cover shutdownTimeoutSeconds, cluster.drainSeconds and 10 seconds to exit" (add (int $v.terminationGracePeriodSeconds) (sub (add $limit 10) $available))) }}
{{- end -}}
{{- default (max 1 (min 3600 (sub $available 15))) $limit -}}
{{- end -}}

{{- define "sync.validate" -}}
{{- include "sync.validateStorage" . -}}
{{- include "sync.validateSpaces" . -}}
{{- if lt (include "sync.spoolBytes" .Values.uploads.spoolSize | int64) 67108864 -}}
{{ fail "uploads.spoolSize must be at least 64MiB" }}
{{- end -}}
{{- $v := .Values -}}
{{- if not (regexMatch "^[a-z]" (include "sync.fullname" .)) -}}
{{ fail "Use a release name or fullnameOverride beginning with a letter" }}
{{- end -}}
{{- $office := $v.web.office -}}
{{- if ne (eq $office.mode "local") (not (empty $office.existingClaim)) -}}
{{ fail "Set web.office.existingClaim exactly when web.office.mode is local" }}
{{- end -}}
{{- if eq $office.existingClaim (default (printf "%s-data" (include "sync.fullname" .)) $v.persistence.existingClaim) -}}
{{ fail "Use a dedicated read-only Office claim separate from the Sync data volume" }}
{{- end -}}
{{- $fs := $v.filesystem -}}
{{- if $fs.enabled -}}
{{- if $v.cluster.enabled -}}
{{ fail "Filesystem libraries require a single API writer" }}
{{- end -}}
{{- if not (and $fs.existingSecret $fs.rootClaim $fs.indexClaim) -}}
{{ fail "Set filesystem.existingSecret, rootClaim and indexClaim for filesystem libraries" }}
{{- end -}}
{{- $data := default (printf "%s-data" (include "sync.fullname" .)) $v.persistence.existingClaim -}}
{{- $claims := list $fs.rootClaim $fs.indexClaim $data $office.existingClaim -}}
{{- if ne (len (uniq $claims)) (len $claims) -}}
{{ fail "Use separate claims for public library files, private local indexes, encrypted storage and Office" }}
{{- end -}}
{{- end -}}
{{- $origins := list (lower $v.publicUrl) -}}
{{- $clients := list "drive-web" -}}
{{- if $v.admin.publicUrl -}}
{{- if has (lower $v.admin.publicUrl) $origins -}}
{{ fail "Leave admin.publicUrl empty to use the API origin" }}
{{- end -}}
{{- $origins = append $origins (lower $v.admin.publicUrl) -}}
{{- end -}}
{{- if and $v.web.assetImages (not $v.web.enabled) -}}
{{ fail "web.assetImages requires web.enabled=true" }}
{{- end -}}
{{- if $v.web.enabled -}}
{{- if has (lower $v.web.publicUrl) $origins -}}
{{ fail "Use a separate web.publicUrl for Drive" }}
{{- end -}}
{{- range $v.web.assetImages -}}
{{- if and (not .digest) (eq .tag $v.web.image.tag) (eq .repository $v.web.image.repository) (not $v.web.image.digest) -}}
{{ fail "web.assetImages must name other releases than web.image" }}
{{- end -}}
{{- end -}}
{{- if eq $v.image.repository "sync-host" -}}
{{ fail "Select the sync-api image using image.repository for a split deployment" }}
{{- end -}}
{{- $origins = append $origins (lower $v.web.publicUrl) -}}
{{- end -}}
{{- range $app := $v.browserApps -}}
{{- if or (has (lower $app.origin) $origins) (has $app.clientId $clients) -}}
{{ fail "Every browser application needs a distinct origin and clientId" }}
{{- end -}}
{{- $origins = append $origins (lower $app.origin) -}}
{{- $clients = append $clients $app.clientId -}}
{{- end -}}
{{- range $origin := $origins -}}
{{- if gt (int (trimPrefix ":" (regexFind ":[0-9]+$" $origin))) 65535 -}}
{{ fail "Invalid publicUrl port" }}
{{- end -}}
{{- if and (hasPrefix "https://" $v.publicUrl) (not (hasPrefix "https://" $origin)) -}}
{{ fail "An HTTPS API requires HTTPS browser origins" }}
{{- end -}}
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
{{- $recovery := default dict $v.database.cnpg.recovery -}}
{{- $sources := default list $v.database.cnpg.externalClusters -}}
{{- if and (or $recovery $sources) (ne $v.database.mode "cnpg") -}}
{{ fail "database.cnpg.recovery and externalClusters require database.mode=cnpg" }}
{{- end -}}
{{- if $recovery -}}
{{- if not (or $recovery.source $recovery.backup $recovery.volumeSnapshots) -}}
{{ fail "database.cnpg.recovery requires a source, backup or volumeSnapshots" }}
{{- end -}}
{{- if and $recovery.backup (or $recovery.source $recovery.volumeSnapshots) -}}
{{ fail "database.cnpg.recovery.backup cannot be combined with source or volumeSnapshots" }}
{{- end -}}
{{- if $recovery.secret -}}
{{ fail "Leave database.cnpg.recovery.secret unset. The API reads the Secret generated by the operator" }}
{{- end -}}
{{- $names := list -}}
{{- range $sources }}{{ $names = append $names .name }}{{ end -}}
{{- if and $recovery.source (not (has $recovery.source $names)) -}}
{{ fail "database.cnpg.recovery.source must name an entry in database.cnpg.externalClusters" }}
{{- end -}}
{{- if or (ne (default "sync" $recovery.database) "sync") (ne (default "sync" $recovery.owner) "sync") -}}
{{ fail "Recover the database and owner named sync, which the API connects as" }}
{{- end -}}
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
{{- if and $v.web.enabled (eq (lower (urlParse $v.publicUrl).hostname) (lower (urlParse $v.web.publicUrl).hostname)) -}}
{{ fail "Use separate hostnames for the API and web routes" }}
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
{{- if $v.metrics.enabled -}}
{{- if not $v.metrics.existingSecret -}}
{{ fail "Set metrics.existingSecret to a Secret containing a dedicated monitoring token" }}
{{- end -}}
{{- if and $v.networkPolicy.enabled (not $v.metrics.ingressFrom) -}}
{{ fail "Set metrics.ingressFrom to allow the collector pods to reach the metrics port" }}
{{- end -}}
{{- if and (not $v.networkPolicy.enabled) $v.metrics.ingressFrom -}}
{{ fail "Enable networkPolicy to enforce metrics.ingressFrom" }}
{{- end -}}
{{- end -}}
{{- end -}}

{{- define "sync.officeEnv" -}}
- name: DRIVE_OFFICE
  value: {{ ternary "/opt/office" .mode (eq .mode "local") | quote }}
{{- end -}}

{{- define "sync.officeMount" -}}
- name: office
  mountPath: /opt/office
  readOnly: true
{{- end -}}

{{- define "sync.officeVolume" -}}
- name: office
  persistentVolumeClaim:
    claimName: {{ .existingClaim | quote }}
    readOnly: true
{{- end -}}
