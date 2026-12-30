{{- define "windgap.name" -}}
{{- printf "%s-controller" .Release.Name | trunc 63 | trimSuffix "-" -}}
{{- end -}}

{{- define "windgap.labels" -}}
app.kubernetes.io/name: windgap-controller
app.kubernetes.io/instance: {{ .Release.Name }}
{{- end -}}

{{- define "windgap.defaults" -}}
{{- printf "%s-defaults" .Release.Name | trunc 63 | trimSuffix "-" -}}
{{- end -}}

{{/* The Secret with the certificate of the config stream. */}}
{{- define "windgap.configTLSSecret" -}}
{{- .Values.controller.configStream.tls.existingSecret | default (printf "%s-config-tls" .Release.Name) -}}
{{- end -}}

{{/* The namespaces the controller works in, as a list. Empty for all. */}}
{{- define "windgap.watchNamespaces" -}}
{{- if .Values.watchNamespaces -}}
{{- append .Values.watchNamespaces .Release.Namespace | uniq | sortAlpha | join "," -}}
{{- end -}}
{{- end -}}

{{/* What the controller does in each namespace it works in. */}}
{{- define "windgap.namespaceRules" -}}
- apiGroups: [gateway.networking.k8s.io]
  resources: [gateways, httproutes, listenersets, referencegrants]
  verbs: [get, list, watch]
- apiGroups: [gateway.networking.k8s.io]
  resources: [gateways/status, httproutes/status, listenersets/status]
  verbs: [patch, update]
- apiGroups: [gateway.windgap.dev]
  resources: [windgapparameters]
  verbs: [get, list, watch]
- apiGroups: [discovery.k8s.io]
  resources: [endpointslices]
  verbs: [get, list, watch]
# Certificates of HTTPS listeners. The controller watches only Secrets of
# type kubernetes.io/tls, but RBAC cannot express that limit.
- apiGroups: [""]
  resources: [secrets]
  verbs: [get, list, watch]
# Per Gateway: a ServiceAccount, a Deployment, a Service and a
# PodDisruptionBudget, and an autoscaler where its parameters ask for one,
# written with server-side apply.
- apiGroups: [""]
  resources: [services]
  verbs: [get, list, watch, create, patch]
- apiGroups: [""]
  resources: [serviceaccounts]
  verbs: [get, create, patch]
- apiGroups: [apps]
  resources: [deployments]
  verbs: [get, list, watch, create, patch]
# To check that the pod behind a config stream is one of a Gateway's proxies.
- apiGroups: [""]
  resources: [pods]
  verbs: [get]
- apiGroups: [apps]
  resources: [replicasets]
  verbs: [get]
- apiGroups: [policy]
  resources: [poddisruptionbudgets]
  verbs: [get, create, patch]
- apiGroups: [autoscaling]
  resources: [horizontalpodautoscalers]
  verbs: [get, list, watch, create, patch, delete]
{{- end -}}
