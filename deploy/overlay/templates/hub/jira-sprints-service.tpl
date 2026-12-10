{{- if .Values.hub.jiraSprintSync.secretName }}
apiVersion: v1
kind: Service
metadata:
  name: hub-jira-sprints
  labels:
    app.kubernetes.io/name: {{ .Values.nameOverride | default .Chart.Name | quote }}
    app.kubernetes.io/component: hub
    app.kubernetes.io/instance: {{ .Release.Name | quote }}
spec:
  type: ClusterIP
  selector:
    app.kubernetes.io/name: {{ .Values.nameOverride | default .Chart.Name | quote }}
    app.kubernetes.io/component: hub
    app.kubernetes.io/instance: {{ .Release.Name | quote }}
  ports:
    - name: h2c
      port: 9091
      targetPort: 9091
      protocol: TCP
      appProtocol: kubernetes.io/h2c
{{- end }}
