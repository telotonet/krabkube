# shellcheck shell=bash
# Attach pull credentials for the bench workload registry (ghcr.io) to a cluster.
# Usage: bench_cred <kubectl-command-word> <namespace> [namespace...]
# No-op without GHCR_TOKEN; the public package stays pullable anonymously then.
# Secret/SA attach is best-effort: standalone krab serve has no default SA,
# and an anonymous pull of the public package still works.
bench_cred() {
  [ -n "${GHCR_TOKEN:-}" ] || return 0
  local kc=$1 ns
  shift
  for ns in "$@"; do
    $kc -n "$ns" get secret krab-bench-registry >/dev/null 2>&1 ||
      $kc -n "$ns" create secret docker-registry krab-bench-registry \
        --docker-server=ghcr.io \
        --docker-username="${GHCR_USER:-krab-ci}" \
        --docker-password="$GHCR_TOKEN" >/dev/null || true
    $kc -n "$ns" patch serviceaccount default \
      -p '{"imagePullSecrets":[{"name":"krab-bench-registry"}]}' >/dev/null 2>&1 || true
  done
}
