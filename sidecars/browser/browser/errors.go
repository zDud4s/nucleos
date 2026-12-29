// §spec browser-accoes-fiaveis
package browser

import "strings"

// Category says what kind of failure reached the caller, and so what there is to do about it.
type Category string

const (
	CategoryDNS         Category = "dns"
	CategoryConnect     Category = "connect"
	CategoryTLS         Category = "tls"
	CategoryTimeout     Category = "timeout"
	CategoryBrowserGone Category = "browser-gone"
	CategoryInternal    Category = "internal"
)

// DriverError is an address that did not load. Name is the browser's `net::ERR_*` name, and is the
// only part of it that may be said to the agent; the rest of the text is for the log.
type DriverError struct {
	Category Category
	Name     string
	raw      string
}

func (e *DriverError) Error() string { return "the address did not load: " + e.raw }

// LoadFailed reads the errorText of a navigation that failed.
func LoadFailed(errorText string) *DriverError {
	failure := &DriverError{Category: CategoryInternal, raw: errorText}
	if !strings.HasPrefix(errorText, "net::ERR_") {
		return failure
	}
	failure.Name, _, _ = strings.Cut(errorText, " ")

	switch name := strings.TrimPrefix(failure.Name, "net::ERR_"); {
	case strings.HasPrefix(name, "NAME_"), strings.HasPrefix(name, "DNS_"):
		failure.Category = CategoryDNS
	case strings.HasPrefix(name, "CERT_"), strings.HasPrefix(name, "SSL_"), strings.HasPrefix(name, "BAD_SSL"):
		failure.Category = CategoryTLS
	case name == "TIMED_OUT":
		failure.Category = CategoryTimeout
	default:
		failure.Category = CategoryConnect
	}
	return failure
}
