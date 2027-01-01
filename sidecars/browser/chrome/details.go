// §spec browser-accoes-fiaveis

package chrome

import (
	"strings"

	"nucleosbrowser/browser"
)

// Page text never enters a refusal's detail. The fence's own details name URLs, which the page wrote,
// so what the agent reads is a fixed sentence per consequence. The fence's record keeps the original.

var blockDetails = map[browser.Consequence]string{
	browser.ConsequenceMethod:        "the fence stopped a request that was not a read",
	browser.ConsequenceForm:          "the fence stopped a form submission",
	browser.ConsequenceChannel:       "the fence stopped a connection outside http and https",
	browser.ConsequenceServiceWorker: "the fence stopped a service worker",
	browser.ConsequenceDownload:      "the fence stopped a download",
	browser.ConsequenceNewTarget:     "the page tried to open a new window, which was closed",
	browser.ConsequenceScheme:        "the fence stopped a navigation outside http and https",
	browser.ConsequenceOffAllowlist:  "the fence stopped a request to a site outside this profile's list",
	browser.ConsequenceLoopback:      "the fence stopped a request to this machine",
	browser.ConsequencePageRequest:   "the fence stopped a request the page's script made",
}

// observedDuringAct ends the detail of an act refused by a block.
const observedDuringAct = "; observed during this act"

// blockDetail is the sentence for a block. The original is consulted only for which of the fixed
// sentences applies: whether a person taking the wheel would help.
func blockDetail(consequence browser.Consequence, original string) string {
	sentence, ok := blockDetails[consequence]
	if !ok {
		sentence = "the fence stopped what the page tried to do"
	}
	if strings.Contains(original, "browser_handoff") {
		sentence += "; this profile may read that site and not write to it, and browser_handoff asks a" +
			" person for the wheel"
	}
	return sentence
}
