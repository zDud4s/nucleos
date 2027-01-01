package chrome

import (
	"encoding/json"

	"nucleosbrowser/cdp"
)

func frameEvent(on cdp.SessionID, method, reason string) cdp.Event {
	params, _ := json.Marshal(map[string]any{"frameId": "CHILD", "reason": reason})
	return cdp.Event{Method: method, Session: on, Params: params}
}
