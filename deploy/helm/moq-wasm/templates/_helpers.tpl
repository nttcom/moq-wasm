{{- define "moq-wasm.labels" -}}
app.kubernetes.io/instance: {{ .Release.Name }}
app.kubernetes.io/managed-by: {{ .Release.Service }}
helm.sh/chart: {{ .Chart.Name }}-{{ .Chart.Version }}
{{- end -}}

{{/* The common labels plus the component name, for a resource that also carries a selector. */}}
{{- define "moq-wasm.componentLabels" -}}
{{ include "moq-wasm.labels" .root }}
app.kubernetes.io/name: {{ .name }}
{{- end -}}

{{- define "moq-wasm.selector" -}}
app.kubernetes.io/instance: {{ .root.Release.Name }}
app.kubernetes.io/name: {{ .name }}
{{- end -}}

{{- define "moq-wasm.image" -}}
{{ required "image.registry is required" .root.Values.image.registry }}/{{ .name }}:{{ .tag | default .root.Values.image.tag | required "image.tag is required" }}
{{- end -}}

{{- define "moq-wasm.env" -}}
{{- range $name, $value := . }}
- name: {{ $name }}
  value: {{ $value | quote }}
{{- end }}
{{- end -}}

{{/* `ports` maps each container port name to its number. */}}
{{- define "moq-wasm.service" -}}
apiVersion: v1
kind: Service
metadata:
  name: {{ .root.Release.Name }}-{{ .name }}
  labels:
    {{- include "moq-wasm.labels" .root | nindent 4 }}
  {{- with .annotations }}
  annotations:
    {{- toYaml . | nindent 4 }}
  {{- end }}
spec:
  {{- if and .type (ne .type "ClusterIP") }}
  type: {{ .type }}
  {{- end }}
  {{- with .loadBalancerIP }}
  loadBalancerIP: {{ . }}
  {{- end }}
  {{- with .loadBalancerSourceRanges }}
  loadBalancerSourceRanges:
    {{- toYaml . | nindent 4 }}
  {{- end }}
  selector:
    {{- include "moq-wasm.selector" . | nindent 4 }}
  ports:
    {{- range $name, $port := .ports }}
    - name: {{ $name }}
      port: {{ $port }}
      targetPort: {{ $name }}
    {{- end }}
{{- end -}}

{{- define "moq-wasm.serviceAccount" -}}
apiVersion: v1
kind: ServiceAccount
metadata:
  name: {{ .root.Release.Name }}-{{ .name }}
  labels:
    {{- include "moq-wasm.labels" .root | nindent 4 }}
  {{- with .annotations }}
  annotations:
    {{- toYaml . | nindent 4 }}
  {{- end }}
{{- end -}}

{{/* Grants the Role `name` to the ServiceAccount of the same name. */}}
{{- define "moq-wasm.roleBinding" -}}
apiVersion: rbac.authorization.k8s.io/v1
kind: RoleBinding
metadata:
  name: {{ .root.Release.Name }}-{{ .name }}
  labels:
    {{- include "moq-wasm.labels" .root | nindent 4 }}
roleRef:
  apiGroup: rbac.authorization.k8s.io
  kind: Role
  name: {{ .root.Release.Name }}-{{ .name }}
subjects:
  - kind: ServiceAccount
    name: {{ .root.Release.Name }}-{{ .name }}
    namespace: {{ .root.Release.Namespace }}
{{- end -}}

{{- define "moq-wasm.headless" -}}
{{ .Release.Name }}-relay-headless
{{- end -}}

{{/* Relays dial each other on the Pod network by these names, so the inner certificate must name them. */}}
{{- define "moq-wasm.innerDomain" -}}
{{ include "moq-wasm.headless" . }}.{{ .Release.Namespace }}.svc.cluster.local
{{- end -}}

{{/*
Empty for a single relay, which needs no route registry. Any extra relay group
counts as a second relay, so that scaling one group to 0 does not restart the other.
*/}}
{{- define "moq-wasm.redisUrl" -}}
{{- if or (gt (int .Values.relay.replicas) 1) .Values.relay.groups -}}
redis://{{ .Release.Name }}-redis:6379
{{- end -}}
{{- end -}}

{{- define "moq-wasm.relayUrl" -}}
{{- if .Values.relayUrl -}}
{{ .Values.relayUrl }}
{{- else -}}
https://{{ .Release.Name }}-relay-0.{{ include "moq-wasm.innerDomain" . }}:4433
{{- end -}}
{{- end -}}

{{- define "moq-wasm.vtsUrl" -}}
http://{{ .Release.Name }}-vts:8081/verify
{{- end -}}

{{/* Non-empty when a bot type exists for bot-dispatcher to start. */}}
{{- define "moq-wasm.botDispatcher.enabled" -}}
{{- if or .Values.recorder.enabled .Values.bots.types -}}
true
{{- end -}}
{{- end -}}

{{- define "moq-wasm.otelEnv" -}}
{{- if .Values.observability.enabled -}}
- name: OTEL_EXPORTER_OTLP_ENDPOINT
  value: http://{{ .Release.Name }}-otel-collector:4317
# HyperDX draws nothing for the first point of a cumulative counter, such as
# the one failure a Job counts before it exits.
- name: OTEL_EXPORTER_OTLP_METRICS_TEMPORALITY_PREFERENCE
  value: delta
{{- else if .Values.observability.otlpEndpoint -}}
- name: OTEL_EXPORTER_OTLP_ENDPOINT
  value: {{ .Values.observability.otlpEndpoint | quote }}
{{- with .Values.observability.otlpMetricsTemporality }}
- name: OTEL_EXPORTER_OTLP_METRICS_TEMPORALITY_PREFERENCE
  value: {{ . | quote }}
{{- end }}
{{- end -}}
{{- end -}}

{{- define "moq-wasm.recorder.args" -}}
- --relay
- {{ include "moq-wasm.relayUrl" . }}
{{- if not .Values.relayUrl }}
- --insecure-skip-tls-verify
{{- end }}
- --store
- {{ required "recorder.store is required" .Values.recorder.store }}
{{- end -}}

{{- define "moq-wasm.recorder.volumes" -}}
{{- with .Values.recorder.existingClaim -}}
- name: recordings
  persistentVolumeClaim:
    claimName: {{ . }}
{{- end -}}
{{- end -}}

{{- define "moq-wasm.recorder.volumeMounts" -}}
{{- if .Values.recorder.existingClaim -}}
- name: recordings
  mountPath: /recordings
{{- end -}}
{{- end -}}

{{/* The image runs as uid 65532, which must be able to write the claimed volume. */}}
{{- define "moq-wasm.recorder.securityContext" -}}
{{- if .Values.recorder.existingClaim -}}
fsGroup: 65532
{{- end -}}
{{- end -}}

{{- define "moq-wasm.recorder.searchEnabled" -}}
{{- if and .Values.qdrant.enabled .Values.recorder.searchEmbeddingUrl -}}
true
{{- end -}}
{{- end -}}

{{- define "moq-wasm.recorder.visualIndex.enabled" -}}
{{- if and (include "moq-wasm.recorder.searchEnabled" .) .Values.recorder.visualIndex.enabled -}}
true
{{- end -}}
{{- end -}}

{{/* RECORDER_SEARCH_* env for the recorder API and the Jobs that index; an empty list when search is not configured. */}}
{{- define "moq-wasm.recorder.searchEnv" -}}
{{- if include "moq-wasm.recorder.searchEnabled" . -}}
- name: RECORDER_SEARCH_QDRANT_URL
  value: http://{{ .Release.Name }}-qdrant:6333
- name: RECORDER_SEARCH_EMBEDDING_URL
  value: {{ .Values.recorder.searchEmbeddingUrl | quote }}
- name: RECORDER_SEARCH_QDRANT_API_KEY
  valueFrom:
    secretKeyRef:
      name: {{ .Release.Name }}-qdrant
      key: api-key
{{- else -}}
[]
{{- end -}}
{{- end -}}

{{/*
A Job that bot-dispatcher or the recorder starts. The starter appends the
arguments and names the Job `generateName` followed by the bot ID
(32 characters) or the recording ID. A Job name is 63 characters at most,
so `generateName` is cut to 31. Every Job gets the OTLP settings of the
services unless `ownEnvOnly` is set, for a bot type of the user's own.
*/}}
{{- define "moq-wasm.job" -}}
{{- $extraEnv := .extraEnv | default list }}
{{- if not .ownEnvOnly }}
{{- $extraEnv = concat $extraEnv (include "moq-wasm.otelEnv" .root | fromYamlArray) }}
{{- end }}
apiVersion: batch/v1
kind: Job
metadata:
  generateName: {{ printf "%s-%s" .root.Release.Name .type | trunc 30 | trimSuffix "-" }}-
  labels:
    {{- include "moq-wasm.labels" .root | nindent 4 }}
    {{- include "moq-wasm.selector" (dict "root" .root "name" .type) | nindent 4 }}
spec:
  backoffLimit: 0
  ttlSecondsAfterFinished: 3600
  # A bot ends by itself at max_seconds; this only stops one that hangs.
  activeDeadlineSeconds: {{ add .maxSeconds 900 }}
  template:
    metadata:
      labels:
        {{- include "moq-wasm.selector" (dict "root" .root "name" .type) | nindent 8 }}
      annotations:
        # Moving the Pod to another node would end the bot.
        cluster-autoscaler.kubernetes.io/safe-to-evict: "false"
    spec:
      # The job quota counts only Pods that have a deadline.
      activeDeadlineSeconds: {{ add .maxSeconds 900 }}
      restartPolicy: Never
      serviceAccountName: {{ .serviceAccountName }}
      # On SIGTERM a bot leaves its room and uploads what it holds.
      terminationGracePeriodSeconds: 300
      {{- with .securityContext }}
      securityContext:
        {{- toYaml . | nindent 8 }}
      {{- end }}
      containers:
        - name: main
          image: {{ .image }}
          imagePullPolicy: {{ .root.Values.image.pullPolicy }}
          {{- if or .env $extraEnv }}
          env:
            {{- with .env }}
            {{- include "moq-wasm.env" . | nindent 12 }}
            {{- end }}
            {{- with $extraEnv }}
            {{- toYaml . | nindent 12 }}
            {{- end }}
          {{- end }}
          {{- with .envFromSecret }}
          envFrom:
            - secretRef:
                name: {{ . }}
          {{- end }}
          {{- with .resources }}
          resources:
            {{- toYaml . | nindent 12 }}
          {{- end }}
          {{- with .volumeMounts }}
          volumeMounts:
            {{- toYaml . | nindent 12 }}
          {{- end }}
      {{- with .volumes }}
      volumes:
        {{- toYaml . | nindent 8 }}
      {{- end }}
{{- end -}}
