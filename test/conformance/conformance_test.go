//go:build conformance

// Runs the upstream Gateway API conformance suite against the cluster it can
// reach: in-cluster credentials in a pod, or KUBECONFIG. Options come from
// flags, see `task conformance`.
//
// The suite sends requests to Gateway addresses, so it has to run where those
// are reachable: inside the cluster network, not from a laptop next to k3d.
package conformance

import (
	"testing"

	"sigs.k8s.io/gateway-api/conformance"
)

func TestConformance(t *testing.T) {
	// The suite prints its report to the log when the last test ends.
	conformance.RunConformanceWithOptions(t, conformance.DefaultOptions(t))
}
