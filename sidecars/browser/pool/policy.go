// §spec pilar-de-browser

package pool

import (
	"fmt"

	"nucleosbrowser/browser"
	"nucleosbrowser/fence"
	"nucleosbrowser/profile"
)

// Policy turns the núcleo's decision into the fence the browser will enforce.
//
// # Why there are two enums for one idea
//
// profile.Kind says which directory; fence.ProfileKind says which rule. Keeping them apart means
// neither package imports the other. A mapping bug here would run a session under the wrong rule,
// but it cannot be quiet: fence.Policy.Validate refuses a project profile with an empty list and an
// ephemeral one with any list, so a swapped kind becomes a loud ErrFenceNotAttached.
func Policy(placement browser.Placement) (fence.Policy, error) {
	return policyFor(placement, fence.Policy.Validate)
}

// EmbeddedPolicy is [Policy] for the shell's embedded environment: a project with no admitted site
// yet is a fence that admits nothing, not a refusal (see [fence.Policy.ValidateEmbedded]).
func EmbeddedPolicy(placement browser.Placement) (fence.Policy, error) {
	return policyFor(placement, fence.Policy.ValidateEmbedded)
}

func policyFor(placement browser.Placement, validate func(fence.Policy) error) (fence.Policy, error) {
	if err := placement.Profile.Validate(); err != nil {
		return fence.Policy{}, fmt.Errorf("%w: %v", browser.ErrFenceNotAttached, err)
	}

	var kind fence.ProfileKind
	switch placement.Profile.Kind {
	case profile.Project:
		kind = fence.Project
	case profile.Ephemeral:
		kind = fence.Ephemeral
	default:
		// Unreachable while Validate is the first thing this function does, and written out anyway:
		// a kind added to profile and forgotten here must not fall through to whichever fence rule
		// happens to be the zero value.
		return fence.Policy{}, fmt.Errorf("%w: no fence rule for profile kind %q",
			browser.ErrFenceNotAttached, placement.Profile.Kind)
	}

	policy := fence.Policy{
		Profile:  kind,
		Origins:  placement.Origins,
		Writable: placement.Writable,
		// Loopback is what the person admitted (local_origins), empty by default, which means the
		// fence admits none of it. This machine's own services — the núcleo's API, the other
		// sidecars — are reachable from a page unless refused; ForbiddenPorts keeps those closed even
		// if an entry names them.
		// A non-loopback entry fails validation below.
		Loopback:       placement.LocalOrigins,
		ForbiddenPorts: placement.ForbiddenPorts,
	}
	if err := validate(policy); err != nil {
		return fence.Policy{}, fmt.Errorf("%w: %v", browser.ErrFenceNotAttached, err)
	}
	return policy, nil
}
