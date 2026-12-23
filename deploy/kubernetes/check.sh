#!/usr/bin/env bash
# Renders every overlay and checks the services that must stay single:
#   - the API keeps the running jobs in memory: one replica, never two during
#     a rollout, no autoscaler;
#   - the Redpanda StatefulSet is a one-broker cluster: more replicas would be
#     separate clusters behind one name.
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

docs.each do |d|
  name = "#{d["kind"]} #{d.dig("metadata", "name")}"
  scaled = d.dig("spec", "scaleTargetRef", "name")
  errors << "#{name} scales #{scaled}" if %w[scrapix-api redpanda].include?(scaled)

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
