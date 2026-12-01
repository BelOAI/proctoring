{{- define "proctoring.labels" -}}
app.kubernetes.io/name: proctoring
app.kubernetes.io/instance: {{ .Release.Name }}
app.kubernetes.io/managed-by: {{ .Release.Service }}
{{- end -}}

{{- define "proctoring.serverImage" -}}
{{- if and .Values.image.requireDigest (not (regexMatch "^sha256:[0-9a-f]{64}$" .Values.image.digest)) -}}
{{- fail "release chart requires image.digest to be a sha256 OCI digest" -}}
{{- end -}}
{{- if .Values.image.digest -}}
{{ printf "%s@%s" .Values.image.repository .Values.image.digest | quote }}
{{- else -}}
{{ printf "%s:%s" .Values.image.repository (.Values.image.tag | default .Chart.AppVersion) | quote }}
{{- end -}}
{{- end -}}

{{- define "proctoring.workerImage" -}}
{{- if and .Values.images.analysisWorker.requireDigest (not (regexMatch "^sha256:[0-9a-f]{64}$" .Values.images.analysisWorker.digest)) -}}
{{- fail "release chart requires images.analysisWorker.digest to be a sha256 OCI digest" -}}
{{- end -}}
{{- if .Values.images.analysisWorker.digest -}}
{{ printf "%s@%s" .Values.images.analysisWorker.repository .Values.images.analysisWorker.digest | quote }}
{{- else -}}
{{ printf "%s:%s" .Values.images.analysisWorker.repository (.Values.images.analysisWorker.tag | default .Chart.AppVersion) | quote }}
{{- end -}}
{{- end -}}

{{- define "proctoring.entitlementsImage" -}}
{{- if and .Values.images.platformEntitlements.requireDigest (not (regexMatch "^sha256:[0-9a-f]{64}$" .Values.images.platformEntitlements.digest)) -}}
{{- fail "release chart requires images.platformEntitlements.digest to be a sha256 OCI digest" -}}
{{- end -}}
{{- if .Values.images.platformEntitlements.digest -}}
{{ printf "%s@%s" .Values.images.platformEntitlements.repository .Values.images.platformEntitlements.digest | quote }}
{{- else -}}
{{ printf "%s:%s" .Values.images.platformEntitlements.repository (.Values.images.platformEntitlements.tag | default .Chart.AppVersion) | quote }}
{{- end -}}
{{- end -}}
