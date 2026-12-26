package adapter

import (
	"encoding/json"
	"io/fs"
	"reflect"
	"slices"
	"testing"

	"nucleoschannelkit/contract"
	"nucleoschannelkit/contract/fixtures"
)

func helloFixture(t *testing.T) []byte {
	t.Helper()
	b, err := fs.ReadFile(fixtures.FS(), "hello/telegram-full.json")
	if err != nil {
		t.Fatal(err)
	}
	return b
}

func TestCapsMatchSharedFixture(t *testing.T) {
	want, err := contract.DecodeStrict[contract.Hello](helloFixture(t))
	if err != nil {
		t.Fatal(err)
	}
	got := Capabilities()
	// The shared fixture predates topics and inbound video, which this adapter declares on top of it.
	want.Capabilities.Topics = true
	want.Capabilities.MediaIn = append(want.Capabilities.MediaIn, contract.MediaVideo)
	if !reflect.DeepEqual(got, *want.Capabilities) {
		t.Fatalf("capabilities differ from fixture:\n got %+v\nwant %+v", got, *want.Capabilities)
	}
	if got.MaxText == nil || *got.MaxText != 4096 {
		t.Fatalf("max_text = %v, want 4096", got.MaxText)
	}
}

func TestCapsVideoIsInboundOnly(t *testing.T) {
	c := Capabilities()
	if !slices.Contains(c.MediaIn, contract.MediaVideo) {
		t.Fatalf("media_in = %v, want video", c.MediaIn)
	}
	if slices.Contains(c.MediaOut, contract.MediaVideo) {
		t.Fatalf("media_out = %v, want no video", c.MediaOut)
	}
}

func TestCapsHello(t *testing.T) {
	h := Hello()
	if h.Kind != "telegram" || h.Version != contract.Version {
		t.Fatalf("hello = %q %q", h.Kind, h.Version)
	}
	b, err := json.Marshal(h)
	if err != nil {
		t.Fatal(err)
	}
	if _, err := contract.DecodeStrict[contract.Hello](b); err != nil {
		t.Fatalf("DecodeStrict: %v", err)
	}
	want, _ := contract.DecodeStrict[contract.Hello](helloFixture(t))
	// The fixture pins the contract version it was written against (a compatible
	// older minor), while the adapter always announces contract.Version, so the
	// version is asserted above and left out of this comparison.
	want.Version = h.Version
	want.Capabilities.Topics = true
	want.Capabilities.MediaIn = append(want.Capabilities.MediaIn, contract.MediaVideo)
	if !reflect.DeepEqual(h, want) {
		t.Fatalf("hello differs from fixture")
	}
	var wire struct {
		Capabilities map[string]any `json:"capabilities"`
	}
	if err := json.Unmarshal(b, &wire); err != nil {
		t.Fatal(err)
	}
	if wire.Capabilities["topics"] != true {
		t.Fatalf("hello does not declare topics: %s", b)
	}
}
