{{- if .Values.meetingSync.enabled }}
{{- $sync := .Values.meetingSync }}
{{- if not (has "hub-meetings" .Values.hub.callers) }}
{{- fail "meetingSync requires the hub-meetings caller" }}
{{- end }}
{{- if not (regexMatch "@sha256:[0-9a-f]{64}$" $sync.image) }}
{{- fail "meetingSync requires an immutable tools image" }}
{{- end }}
apiVersion: v1
kind: ServiceAccount
metadata:
  name: hub-meeting-sync
  annotations:
    azure.workload.identity/client-id: {{ required "meetingSync.clientId" $sync.clientId | quote }}
automountServiceAccountToken: false
---
apiVersion: batch/v1
kind: CronJob
metadata:
  name: hub-meeting-sync
  annotations:
    argocd.argoproj.io/sync-wave: "2"
spec:
  schedule: {{ $sync.schedule | quote }}
  timeZone: Etc/UTC
  concurrencyPolicy: Forbid
  startingDeadlineSeconds: 300
  successfulJobsHistoryLimit: 2
  failedJobsHistoryLimit: 3
  jobTemplate:
    spec:
      backoffLimit: 1
      activeDeadlineSeconds: 1500
      template:
        metadata:
          labels:
            app.kubernetes.io/instance: {{ .Release.Name }}
            app.kubernetes.io/component: hub-meeting-sync
            azure.workload.identity/use: "true"
        spec:
          serviceAccountName: hub-meeting-sync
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
                name: {{ required "meetingSync.manifestConfigMap" $sync.manifestConfigMap | quote }}
            - name: caller
              secret:
                secretName: hub-caller-hub-meetings
                items:
                  - key: secret
                    path: token
          containers:
            - name: sync
              image: {{ $sync.image | quote }}
              command: [node, /opt/factory/meeting-worker.mjs]
              volumeMounts:
                - {name: config, mountPath: /config, readOnly: true}
                - {name: caller, mountPath: /secrets/hub, readOnly: true}
              resources:
                requests: {cpu: 100m, memory: 128Mi}
                limits: {cpu: 500m, memory: 512Mi}
              securityContext:
                allowPrivilegeEscalation: false
                readOnlyRootFilesystem: true
                capabilities:
                  drop: [ALL]
{{- end }}
