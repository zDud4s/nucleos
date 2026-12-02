// §spec agente-nas-abas-do-dono

package serve

import (
	"errors"
	"net/http"
	"strings"
	"time"

	"nucleosbrowser/browser"
)

// ownerRoutes registers /owner/attach, /owner/detach, /owner/navigations, /owner/navigation/answer and
// /owner/sites. The contract is the comment on browser.OwnerAttachRequest. A driver that cannot attach
// to an owner tab answers 501.
func ownerRoutes(mux *http.ServeMux, token string, driver browser.Driver) {
	owner, _ := driver.(browser.OwnerTabs)

	// handle wraps a route: 501 without an owner-capable driver, the request decoded afresh per call.
	handle := func(path string, serveOwner func(w http.ResponseWriter, r *http.Request, owner browser.OwnerTabs)) {
		mux.HandleFunc(path, authorized(token, func(w http.ResponseWriter, r *http.Request) {
			if owner == nil {
				http.Error(w, "this driver cannot attach to an owner tab", http.StatusNotImplemented)
				return
			}
			serveOwner(w, r, owner)
		}))
	}
	// finish answers 204 on success and the mapped error otherwise.
	finish := func(w http.ResponseWriter, path string, err error) {
		if err != nil {
			writeOwnerError(w, strings.TrimPrefix(path, "/"), err)
			return
		}
		w.WriteHeader(http.StatusNoContent)
	}
	needSession := func(w http.ResponseWriter, id browser.SessionID) bool {
		if strings.TrimSpace(string(id)) == "" {
			http.Error(w, "session_id is required", http.StatusBadRequest)
			return false
		}
		return true
	}

	handle("/owner/attach", func(w http.ResponseWriter, r *http.Request, owner browser.OwnerTabs) {
		var request browser.OwnerAttachRequest
		if !decode(w, r, &request) {
			return
		}
		for field, value := range map[string]string{"cdp_http": request.CDPHTTP, "target_id": request.TargetID} {
			if strings.TrimSpace(value) == "" {
				http.Error(w, field+" is required", http.StatusBadRequest)
				return
			}
		}
		reply, err := owner.AttachOwner(r.Context(), request)
		if err != nil {
			writeOwnerError(w, "owner/attach", err)
			return
		}
		writeJSON(w, reply)
	})

	handle("/owner/detach", func(w http.ResponseWriter, r *http.Request, owner browser.OwnerTabs) {
		var request browser.EmbeddedSessionRequest
		if !decode(w, r, &request) || !needSession(w, request.SessionID) {
			return
		}
		finish(w, "/owner/detach", owner.DetachOwner(r.Context(), request.SessionID))
	})

	handle("/owner/human", func(w http.ResponseWriter, r *http.Request, owner browser.OwnerTabs) {
		var request browser.EmbeddedSessionRequest
		if !decode(w, r, &request) || !needSession(w, request.SessionID) {
			return
		}
		finish(w, "/owner/human", owner.MarkOwnerHuman(r.Context(), request.SessionID))
	})

	handle("/owner/navigations", func(w http.ResponseWriter, r *http.Request, owner browser.OwnerTabs) {
		var request browser.OwnerNavigationsRequest
		if !decode(w, r, &request) || !needSession(w, request.SessionID) {
			return
		}
		wait := time.Duration(request.WaitMS) * time.Millisecond
		if wait < 0 {
			wait = 0
		}
		out, err := owner.OwnerNavigations(r.Context(), request.SessionID, wait)
		if err != nil {
			writeOwnerError(w, "owner/navigations", err)
			return
		}
		if out == nil {
			out = []browser.SuspendedNavigation{}
		}
		writeJSON(w, out)
	})

	handle("/owner/navigation/answer", func(w http.ResponseWriter, r *http.Request, owner browser.OwnerTabs) {
		var request browser.OwnerAnswerRequest
		if !decode(w, r, &request) || !needSession(w, request.SessionID) {
			return
		}
		if strings.TrimSpace(request.ID) == "" {
			http.Error(w, "id is required", http.StatusBadRequest)
			return
		}
		finish(w, "/owner/navigation/answer", owner.AnswerOwnerNavigation(r.Context(), request.SessionID, request.ID, request.Allow))
	})

	handle("/owner/sites", func(w http.ResponseWriter, r *http.Request, owner browser.OwnerTabs) {
		var request browser.OwnerSitesRequest
		if !decode(w, r, &request) || !needSession(w, request.SessionID) {
			return
		}
		finish(w, "/owner/sites", owner.AuthorizeOwnerSites(r.Context(), request.SessionID, request.Sites))
	})
}

// writeOwnerError maps the owner-tab sentinels, then falls back to the embedded and common mappings.
func writeOwnerError(w http.ResponseWriter, verb string, err error) {
	switch {
	case errors.Is(err, browser.ErrTabBusy):
		w.Header().Set("Content-Type", "application/json")
		w.WriteHeader(http.StatusConflict)
		_, _ = w.Write([]byte(`{"error":"tab_busy"}`))
	case errors.Is(err, browser.ErrNoSuchNavigation), errors.Is(err, browser.ErrNotOwnerSession):
		http.Error(w, err.Error(), http.StatusNotFound)
	default:
		writeEmbeddedError(w, verb, err)
	}
}
