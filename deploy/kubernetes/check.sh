#!/usr/bin/env bash
# Renders every overlay and checks the services that must stay single:
#   - the API keeps the running jobs in memory: one replica, never two during
#     a rollout, no autoscaler;
#   - the Redpanda StatefulSet is a one-broker cluster: more replicas would be
#     separate clusters behind one name.
# And what a crawl needs to outlive a pod:
#   - Dragonfly holds the frontier: a volume, and a pinned version to read its
#     snapshots;
#   - the frontier and the workers have an id that stays the same after a
#     restart;
#   - the frontier is never scaled to zero: its queue is not in Kafka.
# Needs kubectl (for its kustomize, no cluster) and ruby (for its YAML parser).
set -euo pipefail

cd "$(dirname "${BASH_SOURCE[0]}")"

status=0
for overlay in overlays/*/; do
    if kubectl kustomize "$overlay" | ruby -ryaml -e '
docs = YAML.load_stream($stdin.read).compact
spec = lambda do |kind, name|
  doc = docs.find { |d| d["kind"] == kind && d.dig("metadata", "name") == name }
  doc ? doc["spec"] : abort("  no #{kind} #{name}")
end
errors = []

api = spec.("Deployment", "scrapix-api")
errors << "the API has #{api["replicas"]} replicas" if api.fetch("replicas", 1) != 1
errors << "the API strategy is not Recreate" if api.dig("strategy", "type") != "Recreate"
redpanda = spec.("StatefulSet", "redpanda")
errors << "Redpanda has #{redpanda["replicas"]} replicas" if redpanda.fetch("replicas", 1) != 1

dragonfly = spec.("StatefulSet", "dragonfly")
data = (dragonfly["volumeClaimTemplates"] || []).map { |v| v.dig("metadata", "name") }
container = dragonfly.dig("template", "spec", "containers", 0)
mounted = container["volumeMounts"].any? { |m| m["mountPath"] == "/data" && data.include?(m["name"]) }
errors << "Dragonfly has no volume claim on /data" unless mounted
errors << "Dragonfly runs #{container["image"]}" if container["image"].end_with?(":latest") || !container["image"].include?(":")

{ "scrapix-frontier" => "INSTANCE_ID", "scrapix-worker-crawler" => "WORKER_ID",
  "scrapix-worker-content" => "WORKER_ID" }.each do |name, id|
  env = spec.("StatefulSet", name).dig("template", "spec", "containers", 0, "env")
  source = env.find { |e| e["name"] == id }
  errors << "#{name} has no stable #{id}" if source&.dig("valueFrom", "fieldRef", "fieldPath") != "metadata.name"
end

docs.each do |d|
  name = "#{d["kind"]} #{d.dig("metadata", "name")}"
  scaled = d.dig("spec", "scaleTargetRef", "name")
  errors << "#{name} scales #{scaled}" if %w[scrapix-api redpanda].include?(scaled)

  target = docs.find { |t| t.dig("metadata", "name") == scaled && t.dig("spec", "template") }
  errors << "#{name} scales no such workload" if scaled && target&.fetch("kind") != d.dig("spec", "scaleTargetRef", "kind")
  floors = d["spec"]&.values_at("minReplicas", "minReplicaCount", "idleReplicaCount")
  errors << "#{name} scales the frontier to zero" if scaled == "scrapix-frontier" && floors.include?(0)

  # On a single pod, a budget only blocks node drains.
  next unless d["kind"] == "PodDisruptionBudget"
  app = d.dig("spec", "selector", "matchLabels", "app.kubernetes.io/name")
  errors << "#{name} covers the single #{app} pod" if %w[scrapix-api redpanda].include?(app)
end
abort(errors.map { |e| "  #{e}" }.join("\n")) if errors.any?
'; then
        echo "$overlay ok"
    else
        echo "$overlay failed" >&2
        status=1
    fi
done
exit $status
