{{- with .Values.secrets.remoteKeys.jiraOAuthCredentials }}
---
apiVersion: external-secrets.io/v1
kind: ExternalSecret
metadata:
  name: hub-jira-oauth
  annotations:
    argocd.argoproj.io/sync-wave: "-1"
  labels:
    app.kubernetes.io/name: {{ $.Values.nameOverride | default $.Chart.Name | quote }}
    app.kubernetes.io/component: hub
    app.kubernetes.io/instance: {{ $.Release.Name | quote }}
spec:
  refreshInterval: 5m
  secretStoreRef:
    kind: {{ $.Values.secrets.store.kind | quote }}
    name: {{ $.Values.secrets.store.name | quote }}
  target:
    name: hub-jira-oauth
    creationPolicy: Owner
  data:
    - secretKey: credentials.json
      remoteRef:
        key: {{ . | quote }}
{{- end }}
