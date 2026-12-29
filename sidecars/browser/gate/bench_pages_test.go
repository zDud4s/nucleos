//go:build browsergate

// §spec pilar-de-browser

package gate_test

import (
	"fmt"
	"html"
	"net/http"
	"net/http/httptest"
	"net/url"
	"strings"
	"testing"
)

// The bench pages: small imitations of the things real sites do that an agent's browser trips over.
// newBenchSite serves them under /bench/<name>, so a gate test opens s.URL+"/bench/spa".

// newBenchSite is a newSite that also serves the bench pages; every other path behaves as newSite's.
//
// A second server stands in for the other origin. Reached as 127.0.0.1 it is cross-origin and
// same-site; reached as localhost it is cross-site. Arrivals on both are recorded on the site.
func newBenchSite(t *testing.T) *site {
	t.Helper()
	s := newSite(t)
	pages := benchPages()
	var cross, crossSite string

	serve := func(w http.ResponseWriter, r *http.Request) {
		s.note(r)
		if r.Method == http.MethodPost {
			w.Header().Set("Content-Type", "text/plain")
			fmt.Fprint(w, "ok")
			return
		}
		name := strings.Trim(strings.TrimPrefix(r.URL.Path, "/bench/"), "/")
		switch name {
		case "api.json":
			w.Header().Set("Content-Type", "application/json")
			fmt.Fprint(w, `{"v":"REAL-DATA-123"}`)
		case "inner":
			n := html.EscapeString(r.URL.Query().Get("n"))
			w.Header().Set("Content-Type", "text/html; charset=utf-8")
			fmt.Fprint(w, benchPage(n, `<p>INNER-`+n+`-TEXT</p><button onclick="r.textContent='`+n+`-clicked'">`+
				n+` frame button</button><input aria-label="`+n+` frame input"><div id=r></div>`))
		case "file.csv":
			w.Header().Set("Content-Type", "text/csv")
			w.Header().Set("Content-Disposition", "attachment; filename=file.csv")
			fmt.Fprint(w, "a,b\n1,2\n")
		case "file.bin":
			w.Header().Set("Content-Type", "application/octet-stream")
			w.Header().Set("Content-Disposition", "attachment")
			_, _ = w.Write(make([]byte, 1000))
		default:
			w.Header().Set("Content-Type", "text/html; charset=utf-8")
			body, ok := pages[name]
			if !ok {
				w.WriteHeader(http.StatusNotFound)
				fmt.Fprint(w, benchPage("nf", "<h1>not found</h1>"))
				return
			}
			body = strings.NewReplacer("{{CROSS}}", cross, "{{CROSS_SITE}}", crossSite).Replace(body)
			fmt.Fprint(w, benchPage(name, body))
		}
	}
	mux := http.NewServeMux()
	mux.HandleFunc("/bench/", serve)
	mux.Handle("/", s.Server.Config.Handler)
	// Swapped before anything has been asked of the server.
	s.Server.Config.Handler = mux

	other := httptest.NewServer(http.HandlerFunc(serve))
	t.Cleanup(other.Close)
	address, err := url.Parse(other.URL)
	if err != nil {
		t.Fatalf("parsing %s: %v", other.URL, err)
	}
	cross = other.URL
	crossSite = "http://localhost:" + address.Port()
	return s
}

func benchPage(title, body string) string {
	return `<!doctype html><html><head><meta charset=utf-8><title>` + title + `</title></head><body>` +
		body + `</body></html>`
}

// benchPages returns the body of each page by name.
func benchPages() map[string]string {
	p := map[string]string{}

	p["spa"] = `<div id=app>Loading...</div><script>
function render(){const p=location.hash||'#home';
 document.getElementById('app').innerHTML=p=='#home'?'<h1>Home view</h1><a href="#about">About us</a> <button id=n>Go pricing</button>':p=='#about'?'<h1>About view</h1><p>SECRET-ABOUT-TEXT</p>':'<h1>Pricing view</h1><p>PRICE-42</p>';
 const n=document.getElementById('n'); if(n) n.onclick=()=>{history.pushState({},'','#pricing');render()};}
addEventListener('hashchange',render);setTimeout(render,1500);</script>`

	p["spaslow"] = `<div id=app>Loading...</div><script>setTimeout(()=>app.innerHTML='<h1>Late content</h1><button>LateButton</button>',4000)</script>`

	p["fetch"] = `<h1>Data page</h1><div id=app>Loading...</div><script>
fetch('/bench/api.json').then(r=>r.json()).then(d=>app.textContent='DATA:'+d.v).catch(e=>app.textContent='FETCH-FAILED '+e)</script>`

	p["xhr"] = `<h1>XHR page</h1><div id=app>Loading...</div><script>var x=new XMLHttpRequest();x.onload=()=>app.textContent='DATA:'+x.responseText;x.onerror=()=>app.textContent='XHR-FAILED';x.open('GET','/bench/api.json');x.send()</script>`

	p["react"] = `<h1>Controlled</h1><label>Name <input id=i></label><label>Upper <input id=u></label><div id=o>state=</div><button id=b>Submit</button><div id=r></div><script>
const d=Object.getOwnPropertyDescriptor(HTMLInputElement.prototype,'value');let st='';
Object.defineProperty(i,'value',{get(){return d.get.call(this)},set(v){d.set.call(this,v)}});
i.addEventListener('input',e=>{st=d.get.call(i);o.textContent='state='+st});
u.addEventListener('input',()=>{const v=d.get.call(u);d.set.call(u,v.toUpperCase())});
b.onclick=()=>r.textContent='submitted:'+st;</script>`

	p["combo"] = `<h1>Fruit</h1><div role=combobox aria-expanded=false tabindex=0 id=c aria-label="Fruit picker">Choose...</div><ul role=listbox id=l hidden></ul><div id=r>picked=</div><script>
['Apple','Banana','Cherry'].forEach(f=>{const o=document.createElement('li');o.setAttribute('role','option');o.textContent=f;o.onclick=()=>{c.textContent=f;l.hidden=true;c.setAttribute('aria-expanded','false');r.textContent='picked='+f};l.appendChild(o)});
c.onclick=()=>{l.hidden=!l.hidden;c.setAttribute('aria-expanded',String(!l.hidden))}</script>`

	p["select"] = `<h1>Sel</h1><label>Country <select id=s><option value="">--</option><option value=pt>Portugal</option><option value=es>Spain</option></select></label><div id=r></div><script>s.onchange=()=>r.textContent='chose:'+s.value</script>`

	p["date"] = `<h1>Dates</h1><label>Start <input type=date id=d></label><label>Custom <input id=cd readonly placeholder="pick"></label><div id=cal></div><div id=r></div><script>
d.onchange=()=>r.textContent='native:'+d.value;
cd.onclick=()=>{cal.innerHTML='';for(let k=1;k<=31;k++){const x=document.createElement('div');x.textContent=k;x.style='display:inline-block;width:2em;cursor:pointer';x.onclick=()=>{cd.value='2026-03-'+k;r.textContent='custom:'+k;cal.innerHTML=''};cal.appendChild(x)}}</script>`

	p["editable"] = `<h1>Editor</h1><div contenteditable=true id=e role=textbox aria-label="Message body" style="border:1px solid;min-height:2em"></div><div contenteditable=true id=e2 style="border:1px solid;min-height:2em">plain editable</div><div id=r></div><script>e.oninput=()=>r.textContent='body:'+e.textContent;e2.oninput=()=>r.textContent='e2:'+e2.textContent</script>`

	p["shadow"] = `<h1>Shadow</h1><div id=h></div><div id=r></div><script>const s=h.attachShadow({mode:'open'});s.innerHTML='<p>INSIDE-SHADOW-TEXT</p><button>Shadow button</button><input aria-label="Shadow input">';s.querySelector('button').onclick=()=>r.textContent='shadow-clicked';s.querySelector('input').oninput=e=>r.textContent='shadow:'+e.target.value</script>`

	p["iframe"] = `<h1>Frames</h1><iframe src="/bench/inner?n=same" width=400 height=150 title=same></iframe><iframe src="{{CROSS}}/bench/inner?n=cross" width=400 height=150 title=cross></iframe>`

	p["overlay"] = `<h1>Settings</h1><button id=go onclick="r.textContent='saved'">Save</button><div id=r></div><div id=ov style="position:fixed;inset:0;background:rgba(0,0,0,.5);color:#fff"><div style="margin:300px auto;width:300px;background:#222">We use cookies <button onclick="ov.remove()">Accept all</button></div></div>`

	p["sticky"] = `<h1>Sticky footer</h1><div style="height:1500px">filler</div><button onclick="r.textContent='bought'">Buy now</button><div id=r></div><div style="height:2000px"></div><div style="position:fixed;bottom:0;left:0;right:0;height:50%;background:#333;color:#fff">Promo bar (no close button)</div>`

	p["infinite"] = `<h1>Feed</h1><ul id=l></ul><script>let n=0;function add(){for(let k=0;k<20;k++){const li=document.createElement('li');li.style.height='60px';li.textContent='item-'+(++n);l.appendChild(li)}}add();addEventListener('scroll',()=>{if(innerHeight+scrollY>document.body.scrollHeight-200&&n<200)add()})</script>`

	p["virtual"] = `<h1>Virtual list</h1><div id=v role=list aria-label="rows" style="height:300px;overflow:auto;position:relative"><div id=s style="height:30000px"></div></div><script>function draw(){const st=Math.floor(v.scrollTop/30);[...v.querySelectorAll('.row')].forEach(e=>e.remove());for(let k=st;k<st+12&&k<1000;k++){const d=document.createElement('div');d.className='row';d.setAttribute('role','listitem');d.style='position:absolute;height:30px;top:'+k*30+'px';d.innerHTML='<button>row-'+k+'</button>';v.appendChild(d)}}v.onscroll=draw;draw()</script>`

	p["newtab"] = `<h1>Links</h1><a href="/bench/target" target=_blank>Open report in new tab</a><br><button onclick="window.open('/bench/target')">Open via script</button>`

	p["target"] = `<h1>TARGET-PAGE-REACHED</h1>`

	p["hover"] = `<style>#m ul{display:none}#m:hover ul{display:block}</style><h1>Menu</h1><div id=m><span>Products</span><ul><li><a href="/bench/target">Widgets</a></li></ul></div><button id=p>File</button><div id=x></div><script>p.onmouseover=()=>x.innerHTML='<button>Export</button>'</script>`

	p["keys"] = `<h1>Shortcuts</h1><div id=r>none</div><input aria-label="box"><script>addEventListener('keydown',e=>{r.textContent='key:'+(e.ctrlKey?'ctrl+':'')+(e.shiftKey?'shift+':'')+(e.metaKey?'meta+':'')+e.key})</script>`

	p["drag"] = `<h1>Kanban</h1><div id=c draggable=true style="border:1px solid;width:100px">Card A</div><div id=z aria-label="Done column" role=region style="height:80px;border:1px dashed">Done column</div><div id=r></div><script>c.ondragstart=e=>e.dataTransfer.setData('t','a');z.ondragover=e=>e.preventDefault();z.ondrop=e=>r.textContent='dropped'</script>`

	p["stale"] = `<h1>Rerender</h1><div id=w></div><div id=r></div><script>let g=0;function mk(){g++;w.innerHTML='<button id=b>Confirm order</button> <span>gen '+g+'</span>';b.onclick=()=>r.textContent='clicked-gen-'+g}mk();setInterval(mk,1500)</script>`

	p["reorder"] = `<h1>Reorder</h1><div id=w></div><div id=r></div><script>const names=['Delete Alice','Delete Bob'];function draw(a){w.innerHTML='';a.forEach(n=>{const b=document.createElement('button');b.textContent='Delete';b.setAttribute('aria-label',n);b.onclick=()=>r.textContent='clicked '+n;w.appendChild(b)})}draw(names);
function reuse(){const bs=w.children;const l=bs[0].getAttribute('aria-label')=='Delete Alice'?names[1]:names[0];const o=l==names[0]?names[1]:names[0];[l,o].forEach((n,i)=>{bs[i].setAttribute('aria-label',n);bs[i].onclick=()=>r.textContent='clicked '+n})}setTimeout(reuse,5000)</script>`

	var rows strings.Builder
	for k := 0; k < 2000; k++ {
		fmt.Fprintf(&rows, `<div class=r><span>Row %d lorem ipsum dolor sit amet</span> <a href="/bench/item/%d">view %d</a></div>`, k, k, k)
	}
	p["long"] = `<h1>Catalogue</h1>` + rows.String() + `<p>NEEDLE-AT-BOTTOM code 7731</p><button>Checkout bottom</button>`

	p["download"] = `<h1>DL</h1><a href="/bench/file.csv" download>Download CSV</a><br><a href="/bench/file.bin">Get binary</a>`

	p["dialog"] = `<h1>Dlg</h1><button onclick="alert('Saved!');r.textContent='after-alert'">Alert</button><button onclick="r.textContent=confirm('Delete everything?')?'yes':'no'">Delete</button><button onclick="r.textContent='p:'+prompt('Your name?')">Ask</button><div id=r></div>`

	p["post"] = `<h1>Post</h1><button onclick="fetch('/bench/api.json',{method:'POST'}).then(()=>r.textContent='posted').catch(e=>r.textContent='POST-FAILED')">Like</button><form action="/bench/target" method=get><input name=q aria-label="Search query"><button>Search</button></form><div id=r></div>`

	p["canvas"] = `<h1>Chart</h1><canvas id=c width=400 height=200></canvas><script>c.getContext("2d").fillText("CANVAS-TEXT 99",50,50)</script>`

	p["icons"] = `<h1>Toolbar</h1><button><svg width=16 height=16><rect width=16 height=16/></svg></button><div onclick="r.textContent='div-clicked'" style="cursor:pointer;border:1px solid;width:120px">Open settings</div><span style="cursor:pointer" class=x id=sp>More options</span><div id=r></div><script>sp.addEventListener('click',()=>r.textContent='span-clicked')</script>`

	p["hello"] = `<h1>hello</h1>`

	p["xsite"] = `<h1>Xsite</h1><iframe src="{{CROSS_SITE}}/bench/inner?n=xs" width=400 height=150></iframe>`

	return p
}
