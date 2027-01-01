// §spec browser-accoes-fiaveis

package chrome

import (
	"encoding/json"

	"nucleosbrowser/browser"
	"nucleosbrowser/cdp"
)

// onDownload reports a download the browser itself refused (a[download], a blob:, a data:), which
// never reaches the fence's response stage. A frame nobody knows is recorded unattributed, which
// fails closed. A download made while a person drives is theirs and is not told to the agent.
//
// Limitation: a click on a blob: <a> that was never inserted in the document raises no event, so it
// still answers done. Nothing is downloaded in that case either.
func (d *Driver) onDownload(event cdp.Event) {
	if event.Method != "Browser.downloadWillBegin" || d.person.Load() != nil {
		return
	}
	var params struct {
		FrameID string `json:"frameId"`
		URL     string `json:"url"`
	}
	if err := json.Unmarshal(event.Params, &params); err != nil {
		return
	}
	owner, _ := d.sessionOfFrame(params.FrameID)
	d.record(blockRecord{
		Session:     owner,
		Consequence: browser.ConsequenceDownload,
		Method:      "GET",
		URL:         params.URL,
		Counts:      true,
	})
}
