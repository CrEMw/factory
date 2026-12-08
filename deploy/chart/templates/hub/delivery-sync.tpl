{{- if .Values.deliverySync.enabled }}
{{- $sync := .Values.deliverySync }}
{{- if not (has "hub-delivery" .Values.hub.callers) }}
{{- fail "deliverySync requires the hub-delivery caller" }}
{{- end }}
{{- if not (regexMatch "@sha256:[0-9a-f]{64}$" $sync.image) }}
{{- fail "deliverySync requires an immutable tools image" }}
{{- end }}
apiVersion: v1
kind: ConfigMap
metadata:
  name: hub-delivery-sync
data:
  config.json: {{ required "deliverySync.config" $sync.config | toJson | quote }}
---
apiVersion: external-secrets.io/v1
kind: ExternalSecret
metadata:
  name: hub-delivery-sources
  annotations:
    argocd.argoproj.io/sync-wave: "-1"
spec:
  refreshInterval: 5m
  secretStoreRef:
    kind: {{ .Values.secrets.store.kind | quote }}
    name: {{ .Values.secrets.store.name | quote }}
  target:
    name: hub-delivery-sources
    creationPolicy: Owner
  data:
    - secretKey: github-key
      remoteRef:
        key: {{ required "deliverySync.remoteKeys.githubPrivateKey" $sync.remoteKeys.githubPrivateKey | quote }}
    - secretKey: jira-client-id
      remoteRef:
        key: {{ required "deliverySync.remoteKeys.jiraClientId" $sync.remoteKeys.jiraClientId | quote }}
    - secretKey: jira-client-secret
      remoteRef:
        key: {{ required "deliverySync.remoteKeys.jiraClientSecret" $sync.remoteKeys.jiraClientSecret | quote }}
---
apiVersion: batch/v1
kind: CronJob
metadata:
  name: hub-delivery-sync
  annotations:
    argocd.argoproj.io/sync-wave: "2"
spec:
  schedule: {{ $sync.schedule | quote }}
  suspend: {{ $sync.suspend }}
  timeZone: Etc/UTC
  concurrencyPolicy: Forbid
  startingDeadlineSeconds: 300
  successfulJobsHistoryLimit: 1
  failedJobsHistoryLimit: 3
  jobTemplate:
    spec:
      backoffLimit: 1
      activeDeadlineSeconds: 2400
      template:
        metadata:
          labels:
            app.kubernetes.io/instance: {{ .Release.Name }}
            app.kubernetes.io/component: hub-delivery-sync
        spec:
          automountServiceAccountToken: false
          restartPolicy: Never
          securityContext:
            runAsNonRoot: true
            runAsUser: 1000
            runAsGroup: 1000
            seccompProfile:
              type: RuntimeDefault
          {{- with .Values.nodeSelector }}
          nodeSelector: {{ toYaml . | nindent 12 }}
          {{- end }}
          volumes:
            - name: config
              configMap:
                name: hub-delivery-sync
            - name: sources
              secret:
                secretName: hub-delivery-sources
            - name: caller
              secret:
                secretName: hub-caller-hub-delivery
          containers:
            - name: sync
              image: {{ $sync.image | quote }}
              command: [node, /opt/factory/delivery-worker.mjs]
              env:
                - {name: DELIVERY_CONFIG_FILE, value: /config/config.json}
                - {name: DELIVERY_GITHUB_PRIVATE_KEY_FILE, value: /secrets/sources/github-key}
                - {name: DELIVERY_JIRA_CLIENT_ID_FILE, value: /secrets/sources/jira-client-id}
                - {name: DELIVERY_JIRA_CLIENT_SECRET_FILE, value: /secrets/sources/jira-client-secret}
                - {name: HUB_CALLER_SECRET_FILE, value: /secrets/hub/secret}
              volumeMounts:
                - {name: config, mountPath: /config, readOnly: true}
                - {name: sources, mountPath: /secrets/sources, readOnly: true}
                - {name: caller, mountPath: /secrets/hub, readOnly: true}
              resources:
                requests: {cpu: 50m, memory: 64Mi}
                limits: {cpu: 500m, memory: 256Mi}
              securityContext:
                allowPrivilegeEscalation: false
                readOnlyRootFilesystem: true
                capabilities:
                  drop: [ALL]
{{- end }}
