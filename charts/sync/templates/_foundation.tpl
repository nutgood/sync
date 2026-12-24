{{/* Only the init container sees the seed. The native client updates a
     private copy, retained on this ordinal across pod replacements. */}}
{{- define "sync.fdbInit" -}}
{{- $db := .Values.database.foundationdb -}}
- name: foundationdb-client
  image: {{ include "sync.image" . | quote }}
  imagePullPolicy: {{ .Values.image.pullPolicy }}
  securityContext:
    {{- include "sync.security" . | nindent 4 }}
  command: ["/usr/local/bin/sync-fdb-seed"]
  args: ["/run/seed/fdb.cluster", "/run/foundationdb/state", {{ ternary "plain" "tls" $db.allowPlaintext | quote }}]
  resources: {{ toYaml .Values.resources | nindent 4 }}
  volumeMounts:
    - name: fdb-seed
      mountPath: /run/seed
      readOnly: true
    - name: fdb-client
      mountPath: /run/foundationdb
{{- end -}}

{{- define "sync.fdbEnv" -}}
{{- $db := .Values.database.foundationdb -}}
- name: FSYNC_FDB_CLUSTER_FILE
  value: /run/foundationdb/state/fdb.cluster
- name: FSYNC_FDB_PREFIX
  value: {{ $db.prefix | quote }}
{{- if .Values.cluster.enabled }}
- name: FSYNC_FDB_LIVE_ADDR
  valueFrom:
    fieldRef:
      fieldPath: status.podIP
{{- end }}
{{- if $db.tlsSecret }}
- name: FDB_TLS_CA_FILE
  value: /run/credentials/fdb/ca.crt
- name: FDB_TLS_CERTIFICATE_FILE
  value: /run/credentials/fdb/tls.crt
- name: FDB_TLS_KEY_FILE
  value: /run/credentials/fdb/tls.key
{{- end }}
{{- end -}}

{{- define "sync.fdbVolumes" -}}
{{- $db := .Values.database.foundationdb -}}
{{ include "sync.secretVolume" (dict "name" "fdb-seed" "secret" $db.existingSecret "key" $db.clusterFileKey "file" "fdb.cluster") }}
{{- if $db.tlsSecret }}
- name: fdb-tls
  secret:
    secretName: {{ $db.tlsSecret | quote }}
    defaultMode: 0440
    items:
      - key: ca.crt
        path: ca.crt
      - key: tls.crt
        path: tls.crt
      - key: tls.key
        path: tls.key
{{- end }}
{{- end -}}
