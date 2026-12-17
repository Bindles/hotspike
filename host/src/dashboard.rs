use axum::response::{Html, IntoResponse, Response};

/// A dependency-free status panel: the JSON endpoint is the contract, and this
/// page polls it once a second. It is deliberately tiny so it cannot compete
/// with the reload loop.
pub(crate) async fn dashboard() -> Response {
    const PAGE: &str = r#"<!doctype html>
<html lang="en"><head><meta charset="utf-8"><title>hotspike status</title>
<style>
body{font:14px/1.5 ui-monospace,Consolas,monospace;background:#101317;color:#d7dde5;margin:2rem}
h1{font-size:1.1rem;letter-spacing:.08em;text-transform:uppercase;color:#8fb8ff}
pre{white-space:pre-wrap;background:#171c22;border:1px solid #2a323c;padding:1rem;border-radius:6px}
.bad{color:#ff9a9a}
</style></head><body>
<h1>hotspike dashboard</h1>
<pre id="out">connecting...</pre>
<script>
const out=document.getElementById('out');
async function tick(){
 try{const r=await fetch('/__hot/status.json',{cache:'no-store'});
 const j=await r.json();out.textContent=JSON.stringify(j,null,2);out.className=j.last_error?'bad':'';}
 catch(e){out.textContent='host unavailable: '+e;out.className='bad';}
}
tick();setInterval(tick,1000);
</script></body></html>"#;
    Html(PAGE).into_response()
}
