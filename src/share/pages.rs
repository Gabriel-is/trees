//! The web pages the sharing server shows: a share link's download page,
//! the phone page, and the small "not here" pages. Calm and dark, light when
//! the browser prefers it; nothing loads from the internet.

use crate::entries::human_size;

const STYLE: &str = r#"
:root { --bg:#141418; --card:#1d1d23; --text:#e8e6e1; --weak:#a3a09a; --line:#2c2c34; --accent:#d4683a; --accent-text:#fff; }
@media (prefers-color-scheme: light) {
  :root { --bg:#d9d2c4; --card:#e8e2d6; --text:#1a1a1f; --weak:#55524c; --line:#c4bcac; --accent:#b53a10; --accent-text:#fff; }
}
* { box-sizing: border-box; }
body { margin:0; background:var(--bg); color:var(--text); font: 16px/1.5 system-ui, -apple-system, "Segoe UI", sans-serif; }
main { max-width: 560px; margin: 0 auto; padding: 32px 20px 48px; }
.card { background:var(--card); border:1px solid var(--line); border-radius:14px; padding:22px; margin-bottom:18px; }
h1 { font-size: 22px; margin: 0 0 6px; word-break: break-word; }
h2 { font-size: 18px; margin: 0 0 12px; }
.weak { color: var(--weak); font-size: 15px; }
.btn { display:inline-block; margin-top:16px; padding:12px 22px; border-radius:10px; background:var(--accent); color:var(--accent-text); text-decoration:none; font-size:17px; font-weight:600; border:0; cursor:pointer; }
.row { display:flex; justify-content:space-between; gap:12px; padding:10px 0; border-top:1px solid var(--line); align-items:center; }
.row:first-child { border-top:0; }
.row a { color: var(--text); word-break: break-word; }
.bar { height:6px; background:var(--line); border-radius:3px; overflow:hidden; margin-top:6px; }
.bar > div { height:100%; width:0; background:var(--accent); }
input[type=file] { font-size:16px; color:var(--text); max-width:100%; }
.brand { color: var(--weak); font-size: 15px; margin-bottom: 16px; }
"#;

pub fn escape(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        match c {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&#39;"),
            c => out.push(c),
        }
    }
    out
}

fn page(title: &str, body: &str) -> String {
    format!(
        "<!DOCTYPE html><html lang=\"en\"><head><meta charset=\"utf-8\"><meta name=\"viewport\" content=\"width=device-width, initial-scale=1\">\
         <meta name=\"robots\" content=\"noindex\"><title>{}</title><style>{STYLE}</style></head><body><main>\
         <div class=\"brand\">trees · on your home network</div>{body}</main></body></html>",
        escape(title)
    )
}

/// A share link's page: the file's name and size and a Download button.
pub fn download_page(name: &str, size: u64, href: &str, from: &str, expires: u64) -> String {
    let body = format!(
        "<div class=\"card\"><h1>{name}</h1><div class=\"weak\">{size} · shared from {from}</div>\
         <a class=\"btn\" href=\"{href}\" download>Download</a>\
         <p class=\"weak\" id=\"exp\"></p></div>\
         <script>var d=new Date({expires}*1000);document.getElementById('exp').textContent='This link works until '+d.toLocaleString([], {{weekday:'short',hour:'numeric',minute:'2-digit'}})+'.';</script>",
        name = escape(name),
        size = escape(&human_size(size)),
        from = escape(from),
        href = escape(href),
    );
    page(name, &body)
}

/// The phone page: upload into trees' Downloads, and download what's shared.
/// The phone is signed in by its cookie; uploads also send a header that
/// another site's page can't.
pub fn phone_page(name: &str) -> String {
    let body = format!(
        r#"<div class="card"><h2>Send to {name}</h2>
<div class="weak">Files go into the Downloads folder on {name}.</div>
<p><input id="pick" type="file" multiple></p>
<div id="ups"></div></div>
<div class="card"><h2>Shared from {name}</h2><div id="links" class="weak">Loading…</div></div>
<script>
// The sign-in code has been used: keep it out of the history.
history.replaceState(null, '', '/phone');
function size(n) {{ const u=['bytes','KB','MB','GB','TB']; let i=0; while(n>=1024&&i<u.length-1){{n/=1024;i++;}} return (i?n.toFixed(1):n)+' '+u[i]; }}
// For text and for quoted attributes alike.
function esc(s) {{ return String(s).replace(/[&<>"'`]/g, c=>'&#'+c.charCodeAt(0)+';'); }}
document.getElementById('pick').addEventListener('change', e => {{ for (const f of e.target.files) upload(f); e.target.value=''; }});
function upload(f) {{
  const row=document.createElement('div'); row.className='row';
  row.innerHTML='<div style="flex:1"><div>'+esc(f.name)+'</div><div class="bar"><div></div></div></div><div class="weak">'+size(f.size)+'</div>';
  document.getElementById('ups').prepend(row);
  const bar=row.querySelector('.bar > div'), note=row.querySelector('.weak');
  const x=new XMLHttpRequest();
  x.open('PUT','/api/upload?name='+encodeURIComponent(f.name));
  x.setRequestHeader('{header}', '1');
  x.upload.onprogress=ev=>{{ if(ev.lengthComputable) bar.style.width=(100*ev.loaded/ev.total)+'%'; }};
  x.onload=()=>{{ if(x.status==200){{ bar.style.width='100%'; note.textContent='Sent'; }} else {{ let m='Failed'; try{{m=JSON.parse(x.responseText).error;}}catch(_){{}} note.textContent=m; }} }};
  x.onerror=()=>{{ note.textContent='Failed: connection lost'; }};
  x.send(f);
}}
fetch('/api/links').then(r=>r.json()).then(j=>{{
  const el=document.getElementById('links');
  if(!j.links||!j.links.length){{ el.textContent='Nothing shared right now. Right-click a file in trees → Copy share link.'; return; }}
  el.className=''; el.innerHTML=j.links.map(l=>'<div class="row"><a href="'+esc(l.url)+'">'+esc(l.name)+'</a><span class="weak">'+size(l.size)+'</span></div>').join('');
}}).catch(()=>{{ document.getElementById('links').textContent='Couldn\'t load the list.'; }});
</script>"#,
        name = escape(name),
        header = super::server::PHONE_HEADER,
    );
    page(&format!("trees on {name}"), &body)
}

pub fn pair_page() -> String {
    page("trees", "<div class=\"card\"><h1>Scan the code again</h1><div class=\"weak\">This phone isn't signed in, or its code was already used or ran out. Open trees on the computer, then Tools → Phone, and scan the QR code with this phone's camera.</div></div>")
}

pub fn gone_page() -> String {
    page("Link ended", "<div class=\"card\"><h1>This link has ended</h1><div class=\"weak\">It ran out or was taken back. Ask for a new one.</div></div>")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_are_escaped() {
        let p = download_page("<script>alert(1)</script>.mp4", 2048, "/s/abc/file", "Desk \"PC\"", 0);
        assert!(!p.contains("<script>alert"));
        assert!(p.contains("&lt;script&gt;"));
        assert!(p.contains(&human_size(2048)));
        assert!(p.contains("Desk &quot;PC&quot;"));
        let p = phone_page("<b>");
        assert!(p.contains("&lt;b&gt;") && !p.contains("<b>"));
        // Values that land inside attributes, built here or in the page's script.
        let p = download_page("a", 1, "/s/x\" onclick=\"y", "'", 0);
        assert!(p.contains("href=\"/s/x&quot; onclick=&quot;y\"") && p.contains("&#39;"));
        assert!(phone_page("PC").contains(r#"replace(/[&<>"'`]/g"#));
    }
}
