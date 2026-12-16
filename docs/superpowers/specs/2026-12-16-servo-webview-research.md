# BOT-25 research: a GPUI webview component (Servo vs wry vs browser)

Date: 2026-12-16. Linear: BOT-25 "Research: a GPUI Kit webview component built on Servo".
Versions studied: `servo` 0.9.0 (crates.io, published 2026-12-10), `wry` 0.58.2 (published 2026-11-26),
`gpui-pre` / `gpui-pre-platform` 0.3.16, `gpui-component` 0.13.0. Machine: Apple M3 Max, 16 cores (from the wry spike report).
Two spikes were built overnight under `/Users/sam/botabot/spikes/`. Nothing in the app (`src/`) was changed.

## 1. Recommendation

Use the system webview (WKWebView) on macOS, hosted in GPUI through `gpui::NativeView`, not Servo.
Both engines rendered in a GPUI window, so the choice comes down to isolation and cost.
WKWebView gives what untrusted previews need today: an OS process sandbox, a fresh non-persistent data store per view,
a real JavaScript-off switch, and a content rule list that stopped every request to a second origin in the spike.
Servo 0.9.0 has no process sandbox on Apple Silicon, no JS-off switch, one shared storage jar for all views, adds about 94 MB to the binary,
needs patched copies of two crates to build next to GPUI, and leaves ECharts' SVG renderer blank.
Windows and Linux have no NativeView in gpui-pre 0.3.16, so there the first answer is to open the gateway URL in the system browser; revisit Servo after its next LTS.

Draft follow-up issue (not created in Linear):

> **Title:** WebView component (macOS): WKWebView in GPUI via NativeView, previews through the gateway only
>
> **Description:** Add a `WebView` element to Botabot's GPUI kit for Forge previews, HTML previews and rich documents beside the chat.
> macOS only in this issue. Build a WKWebView with `objc2-web-kit` (or wry 0.58.2, see the Cmd-key note) and host it with `gpui::NativeView`.
> Each view gets its own non-persistent data store, a content rule list that blocks everything except this conversation's gateway origin
> (or a `botabot-preview:` custom scheme handled in Rust), a navigation handler, denied new windows and downloads, devtools off in release,
> and JavaScript off unless the owner allows it. The gateway adds a strict CSP to every preview response.
> Loads always go through Botabot's gateway (per conversation, Entra-checked, owner only), never a sandbox port.
> Done when: a Forge React + Vite build and an HTML preview show beside the chat; a hostile test page (fetch, XHR, WebSocket, img, beacon,
> `file:///etc/hosts`, `window.open`, `localStorage` across two views) leaks nothing; Cmd-C/V/A and IME work in page fields with real
> hardware input; GPUI popovers draw over the page. Windows/Linux: "Open in browser" through the gateway URL.

## 2. What the spikes showed

Both spikes are standalone crates with their own empty `[workspace]` and their own `target/`.
All input in both spikes was synthetic (GPUI `PlatformInput` for Servo, AppKit `NSWindow.sendEvent` for wry). Real hardware input and IME were not tested in either.

### Spike A: Servo 0.9.0 in GPUI (`/Users/sam/botabot/spikes/servo-webview`)

Outcome: rendered in GPUI. README: `/Users/sam/botabot/spikes/servo-webview/README.md`.

How it works: Servo renders into a `SoftwareRenderingContext` (on macOS this is CGL on an IOSurface, not a CPU rasteriser).
The waker sends on an `async_channel`; a GPUI foreground task calls `spin_event_loop`. On `notify_new_frame_ready` the pane calls
`webview.paint()`, `read_to_image`, `present()`, swaps RGBA to BGRA and paints an `Arc<RenderImage>` with `window.paint_image`.

Works (evidence in `/Users/sam/botabot/spikes/servo-webview/evidence/`):
- Servo frames drawn by GPUI in a gpui-component `Root` window: `gui-static-1-loaded-gpui-window.png` (GPUI's own Metal render of the real window; the verifier opened it).
- Waker to GPUI task to `spin_event_loop` (static session: 64 wakes, 23 frames; `gui-static.log`).
- `read_to_image` already returns top-down rows (servo-paint-api 0.9.0 `rendering_context.rs` ~747); no y-flip needed.
- Clicks, typing ("hello servo" echoed by a React controlled input), wheel scroll (-400 px gave `scrollY=400`), resize (1600x1060 device px, `innerWidth=800x530 dpr=2`): `gui-static-selftest.txt`, `gui-react-selftest.txt`, `gui-react-2-input-gpui-window.png`, `gui-static-3-scrolled-gpui-window.png`, `gui-static-4-resized-gpui-window.png`.
- CSS grid, flexbox, canvas 2D, static inline SVG, ES2024; React 19 + Vite 6 production build with ECharts in canvas mode: `offscreen-react-echarts-canvas.png`, `gui-react-2-input-gpui-window.png`.
- Ephemeral storage across restarts (`config_dir: None`, `temporary_storage: true`): `offscreen-static-gateway-run1.log`, `run2.log`.
- Gateway-only network with `load_web_resource` intercept + cancel: the second-origin listener got no hits in policy runs (`gateway-server.log`, `offscreen-static-gateway-run1.log`).
- Scripts off through a gateway CSP `script-src 'none'`: `offscreen-static-csp-noscript.log` ("js: not run").
- Multiprocess mode runs; the policy still applies: `offscreen-static-multiprocess.log`.

Fails or missing:
- ECharts SVG renderer draws an empty chart (33 `<svg path>` in the DOM, nothing painted): `offscreen-react-echarts-svg.png`, `offscreen-react-echarts-svg.log`. Fits servo#50091 and #45318. SVG `<text>` ignores page CSS fonts.
- Inline SVG is loaded as `data:image/svg+xml`, so a strict policy must allow `data:` and `blob:` or inline SVG breaks.
- `localStorage` is shared between WebViews in one Servo (`offscreen-static-gateway-run1.log`: view1 sees view0's value). `clear_site_data` helps only for views shown one after another (`offscreen-static-gateway-cleared.log`).
- `Opts.sandbox = true` panics on aarch64 (servo 0.9.0 `servo.rs:1533`): `offscreen-static-sandbox.log`.
- No JS-off preference; only CSP works.
- Two crate patches needed: `patches/zed-font-kit` (freetype-sys `links`, 0.20 to 0.23) and `patches/gpui-pre` (icu_segmenter ^2.3 to 2.1, because mozjs_sys pins ICU 2.1).
- CPU readback path: 6.6-8.5 ms per frame at 2200x1542 px, before GPUI's texture upload (upload not measured).
- Not implemented: IME, cursor mapping, clipboard, select/context menus, zero-copy.
- Request/navigation hooks `request_navigation` deny and `request_create_new` deny were implemented but not exercised by a hostile page. Proxy-env override was set, not tested.

### Spike B: wry 0.58.2 / WKWebView in GPUI (`/Users/sam/botabot/spikes/wry-webview`)

Outcome: rendered in GPUI, in two modes. README: `/Users/sam/botabot/spikes/wry-webview/README.md`.
Child mode: wry `build_as_child` on GPUI's window handle, `set_bounds` from prepaint. Native mode: the same WKWebView detached with
`removeFromSuperview` and re-hosted with `gpui::NativeView`.

Works (evidence in `/Users/sam/botabot/spikes/wry-webview/evidence/`):
- Static page (grid, flex, canvas, inline SVG) in both modes: `static-native-window.png`, `static-child-window.png`, `static-native-webview.png`.
- React 19 + Vite + ECharts with both canvas and SVG renderers: `react-native-webview.png`, `react-child-window.png` (verifier opened them).
- Overlays: in native mode a GPUI overlay covers the page (`static-native-window.png`); in child mode the webview covers it (`static-child-window.png`).
- Layout tracking in child mode: WKWebView frame equals GPUI element bounds before and after resize (`static-child.log`: 252,12 636x617, then 836x796). In native mode the GPUI bounds were not logged ("GPUI element bounds: None" in `static-native.log`), so native-mode tracking is **unverified** by log; `static-native-resized-window.png` shows a resized page.
- Focus handoff: click in the page field makes WryWebView first responder; click on the GPUI sidebar returns keys to GPUI. Child mode needed `focus_parent()`; NativeView does it itself (`static-native.log`, `static-child.log`).
- Scroll: `scrollY` 0 to 400 in both modes.
- Isolation (matrix in `run-isolation.sh`, results in `isolation-summary.txt`): incognito storage empty every run (default store persisted under `~/Library/WebKit/<binary>`); WKContentRuleList blocked fetch, img and the WebSocket handshake, with zero requests at the second origin (compiled in 4 ms); `with_javascript_disabled` stopped every script; WebKit blocked `file://` fetch by default.
- Page runs in separate WebContent, Networking and GPU processes (observed).
- wry and gpui-component 0.13.0 resolve together with no `links` conflict and no patches.

Fails or missing:
- Child mode cannot show GPUI overlays over the page (design limit).
- Cmd-A did not select all (field became "hi gpuiZ"), though page JS saw the meta+a keydown. Likely cause, unverified: no Edit menu in the spike, and wry's `performKeyEquivalent` returns NO for child views (`wry-0.58.2/src/wkwebview/class/wry_web_view.rs:44-56`, tauri#9426). The failure is the editing command, not JS key delivery.
- Navigation handler alone does not limit the network: img, fetch and the WebSocket handshake still reached the other origin (`iso-navhandler.log`).
- JS off does not stop plain HTML subresources: the `<img>` still loaded from the other origin (`iso-nojs.log`, `iso-nojs-webview.png`).
- New-window and download handlers were set but not exercised.
- Not tested: Windows, Linux, IME, real hardware input, gateway auth through a custom scheme.

Both spikes found the same unrelated issue: the Forge TS starter's `package-lock.json` has no `@rollup/rollup-darwin-arm64` (or linux-arm64) entry, so `npm run build` fails on Apple Silicon until `npm install --no-save @rollup/rollup-darwin-arm64@4.71.1`.

### Real sites (added 2026-12-16, by hand)

Both spikes, no origin restriction, same Mac:

| Site | Servo 0.9.0 | WKWebView (wry 0.58.2) |
|---|---|---|
| www.datadoghq.com | Rendered the desktop layout cleanly (nav, hero, dashboard image). One script failed: Alpine.js `unexpected token ':'`, so some interactive parts may not work. Peak RSS 330 MB. `spikes/servo-webview/evidence/real/servo-datadog.png` | Rendered correctly (narrow layout: the spike's view is about 640 pt wide). App 252 MB + WebContent 312 MB. `spikes/wry-webview/evidence/real-datadog-webview.png` |
| entra.microsoft.com | Microsoft served "The request is blocked." (most likely it refuses an unfamiliar browser signature). `servo-entra.png` | Rendered the Azure sign-in page. `real-entra-webview.png` |

Servo's layout and painting hold up on a heavy marketing site, but real sites can refuse it or hit script gaps. That doesn't change the recommendation; for Forge's own previews it matters less.

### Measurements

| | Servo spike | wry spike |
|---|---|---|
| Clean release build | 186 s (3.1 min) wall, 1825 s CPU, peak 7.6 GB RAM, target/ 3.6 GB, 1128 packages; prebuilt SpiderMonkey, warm registry (`servo-webview/build-clean.log`) | 77 s for the whole spike; wry crate 1.5 s, objc2-web-kit 3.0 s; baseline GPUI app 48 s (`wry-webview/clean-build.log`) |
| Incremental relink | 7.3 s | not measured |
| Stripped binary | 118.6 MB (118,598,976 bytes, no LTO, default features). Botabot's release binary is 24.3 MB (spike report, not rechecked), so Servo adds about 94 MB | 17.6 MB (17,592,448 bytes) vs 16.7 MB baseline: wry adds about 0.86 MB |
| RSS, one view | 264 MB (static) to 291 MB (React + ECharts) at 2200x1542 px Retina; same GPUI window without Servo 95 MB. Headless 1024x800 @1x: 83-98 MB | App 113 MB vs 63 MB baseline (window sizes differ, delta approximate) + WebContent 30 MB (static) / 75 MB (React) + Networking ~21 MB + GPU ~28 MB (one sample; `rss-only.txt`) |
| Multiprocess RSS | Parent 54-62 MB (`offscreen-static-multiprocess.log`); content process ~66 MB is **unverified** (no saved log) | n/a (always out of process) |
| Process start to first frame | 162-167 ms over 3 runs (Servo instance 40-80 ms; first frame 50-60 ms after pane creation) | 423-822 ms to first non-blank snapshot |
| load_url to first frame | not measured separately | ~240 ms warm, 411 ms cold (static); ~325 ms React. Includes snapshot polling |
| Per-frame cost | 6.6-8.5 ms readback + swap + RenderImage at 3.4 MP | none (compositor draws the native view) |

The startup rows are not a clean like-for-like comparison: wry's figures include snapshot polling, and the wry process-start figure includes building the WKWebView stack. Servo reached its first frame sooner from process start in these runs, but given the different methods this is indicative only.

## 3. Answers to the six questions

### 3.1 Embedding

Servo can render into a GPUI element. Proven path: `SoftwareRenderingContext` plus CPU readback into `RenderImage` (Spike A).
- Servo always renders with OpenGL through surfman 0.14 (CGL on macOS). It exports `WindowRenderingContext`, `OffscreenRenderingContext` and `SoftwareRenderingContext`, and `RenderingContext` is a public trait (servo-paint-api 0.9.0 `rendering_context.rs` lines 29-90, 290-560).
- On macOS, surfman's `create_software_adapter()` returns the low-power GPU adapter (surfman-0.14.0 `src/base/io_surface/connection.rs` 91-95); surfaces are IOSurfaces.
- Zero-copy is possible in principle: Slint's example writes a custom `RenderingContext` and wraps the IOSurface as a Metal texture (https://github.com/slint-ui/slint/tree/master/examples/servo). GPUI 0.3.16's `surface()` only accepts NV12 CVPixelBuffers (`gpui-pre-apple-0.3.16/src/metal_renderer.rs:1216`), so this needs a GPUI renderer change. Not tried.
- A native child surface is the other route: `gpui::NativeView` hosts an NSView beneath GPUI content (`gpui-pre-0.3.16/src/window/native_view.rs`). For Servo this would mean a `WindowRenderingContext` on that NSView; not tried, and Servo does not take AppKit events itself (servoshell forwards winit events by hand, `ports/servoshell/desktop/headed_window.rs`), so input would still be forwarded by hand.
- Threading: `Servo`/`WebView` are Rc-based; `EventLoopWaker::wake` may fire on any thread and the embedder calls `spin_event_loop` on the owning thread (servo-embedder-traits 0.9.0 `lib.rs` 241-297). Spike A proved this with a GPUI foreground task.
- Input: `webview.notify_input_event(InputEvent::...)` with `WebViewPoint::Device`, `set_focused`, `resize`, `set_hidpi_scale_factor` (servo 0.9.0 `webview.rs` 300-800). Mouse, keys, wheel, focus and resize were proven with synthetic input. IME is requested via `show_embedder_control(EmbedderControl::InputMethod)`; not implemented. `ImeEvent` already differs between 0.9.0 and main.

WKWebView via NativeView handles layering, hit-testing, first responder and key routing itself, with `reserve_action::<A>()` for app shortcuts (`native_view.rs`; `gpui-pre-0.3.16/examples/native_view.rs` is a live WKWebView). Spike B proved overlays, focus handoff and scroll; Cmd-A editing failed (see 2).

### 3.2 Platforms

- macOS: both work. Servo uses CGL OpenGL (deprecated by Apple); no Metal-native renderer; `vello` is experimental and was not evaluated.
- Windows: Servo has a `no-wgl` feature (ANGLE via mozangle) (servo 0.9.0 `Cargo.toml`); Slint uses it with D3D shared handles. wry uses a WebView2 child HWND; GPUI's Windows window uses DirectComposition (`gpui-pre-windows-0.3.16/src/window.rs:523`), so the child likely sits over all GPUI content. Inferred, not tested.
- Linux: wry `build_as_child` is X11 only and needs GTK3 + WebKitGTK and `gtk::init` (wry-0.58.2 `src/webkitgtk/mod.rs` 126-184); gpui-pre-linux has no GTK. Weak.
- `NativeView::new` fails on every non-macOS platform in gpui-pre 0.3.16 (`native_view.rs:32`; `platform.rs:1385`). Servo's CPU-readback path is the only GPUI-embedded option that is platform-neutral in principle; it was only run on macOS.
- Whether NativeView exists in upstream Zed, or is planned for Windows/Linux, is unverified (gpui-pre's Cargo.toml says "snapshot of zed@344bcda").

### 3.3 Maturity

- Release cadence: monthly with breaking changes; 0.1.0 on 2026-04-13, 0.9.0 on 2026-12-10; LTS lines 0.1.x and 0.6.x, security fixes only (https://crates.io/api/v1/crates/servo; https://book.servo.org/embedding/lts-release.html). Embedding docs are "sparse" (https://book.servo.org/embedding/overview.html); docs.rs failed to build 0.9.0 (https://docs.rs/crate/servo/0.9.0).
- JS: SpiderMonkey ESR 153 from 0.6.0 (https://github.com/servo/servo/releases). Spike A ran ES2024 and a React 19 + Vite 6 production build.
- CSS grid and flex: render in Spike A. Grid became default in the October 2026 work (https://servo.org/blog/2026/11/25/october-in-servo/).
- ECharts canvas: works in Servo. ECharts SVG: blank in Servo (Spike A), fine in WKWebView (Spike B). Open bugs servo#45318, #50091.
- WebGL is an opt-in feature in 0.9.0; WebGL2 also needs a pref (https://docs.rs/crate/servo/0.9.0/features; October blog).
- WPT: 61.6% at end of 2025 (https://blogs.igalia.com/mrego/servo-2025-stats/); a third-party report put SVG at 24.1% in Feb 2026 (https://tangled.org/burrito.space/servo-readiness-report, medium confidence).
- WKWebView has Safari's compatibility; Spike B rendered everything tested.

### 3.4 Isolation

| Requirement | Servo 0.9.0 | WKWebView (wry 0.58.2) |
|---|---|---|
| No shared cookies/storage | Partial. In-memory with `config_dir: None` + `temporary_storage`; but one jar per Servo instance, top-level `is_private = false` hard-coded (servo-constellation 0.9.0 `constellation.rs` 3244, 3489); spike saw `localStorage` shared | Yes. `with_incognito(true)` = `nonPersistentDataStore` (wry `src/wkwebview/mod.rs` 297-307); spike: empty every run. Whether each call gives a separate store is unverified (two-view test not run) |
| Network only to the gateway | Yes. `load_web_resource` sees every fetch, including `data:`/`file:`; zero leaks in spike. Must allow `data:`/`blob:` for inline SVG | Yes, with a WKContentRuleList added via `WebViewExtMacOS::manager()`; zero leaks in spike. Navigation handler alone leaks. WebRTC/DNS prefetch coverage unverified |
| No file access | Yes (policy + Servo refused `file:` from http) | Yes (WebKit default) |
| Scripts off unless allowed | No pref (servo-config 0.9.0 `prefs.rs`); only gateway CSP `script-src 'none'` | Yes, `with_javascript_disabled` (wry `src/wkwebview/mod.rs` 422-429); fixed at build time |
| Process isolation | `multiprocess` Cargo feature is on by default, runtime `Opts.multiprocess` off by default (verifier correction). On Apple Silicon content processes run unsandboxed and `Opts.sandbox` panics (servo-constellation 0.9.0 `sandboxing.rs`; servo 0.9.0 `servo.rs` 1525-1534). Support looks half-wired upstream, not banned | Always out of process: sandboxed WebContent, separate Networking and GPU processes (observed; WebKit bug 183192) |

For both engines the gateway should also send a strict CSP. The token question (custom scheme handled in Rust vs https with a cookie) is open; see 5.

### 3.5 Cost

See the measurements table. Summary on this M3 Max: Servo adds about 94 MB to the binary, about 2 min to a clean release build of the spike (186 s vs a 48 s GPUI baseline in the other spike; different crates, so approximate), and about 170-195 MB RSS per Retina view in-process.
wry adds about 0.86 MB and a few seconds of build; memory sits mostly in WebKit processes (30-75 MB WebContent plus shared helpers).
Published Servo figures (86 MiB stripped, servo#49095; Speedometer 3.1 average 1,063 MB, https://servo.org/blog/2026/12/11/servo-0.9.0-release/) agree in scale. The older "about 8 minutes" build figure (simonw servo-shot) is unverified and overstates the cost here.

### 3.6 Alternatives

- **wry / system webview:** recommended on macOS, via NativeView. Plain wry child mode works on macOS and Windows but covers GPUI overlays (gpui-wry 0.5.0 README says the same: https://docs.rs/crate/gpui-wry/0.5.0/source/README.md). gpui-component 0.13.0 has no webview (local grep); 0.5.1 had one wrapping wry.
- **System browser:** zero cost and full isolation from Botabot, but not beside the chat, and the gateway must accept browser auth for the owner. The practical answer for Windows/Linux now.
- **Future web client:** would need its own Entra login and gateway path; not researched further here.
- **Servo:** viable later for platform-neutral embedding, if it gains an Apple Silicon sandbox, per-view storage, a JS switch and working inline SVG.

## 4. Proposed component API (WKWebView via NativeView, macOS)

Fitted to Spike B. Signatures are a proposal, not built code.

```rust
/// A web page shown inside a GPUI element. macOS only for now.
pub struct WebView { /* NativeView, Retained<WKWebView>, delegate state, focus */ }

pub enum WebSource {
    /// Loaded through Botabot's gateway; never a sandbox port.
    Gateway { conversation: ConversationId, path: String },
    /// Inline HTML, served through the same custom scheme so the same rules apply.
    Html(String),
}

pub struct WebViewOptions {
    pub allow_scripts: bool,          // default false; changing it rebuilds the view
    pub allowed_origin: Origin,       // the conversation's gateway origin (or botabot-preview://<conv>)
    pub devtools: bool,               // default false; release builds ignore it
    pub background: Hsla,             // shown while the native view catches up on resize
}

pub enum NavigationDecision { Allow, Deny, OpenInBrowser }

pub enum WebViewEvent {
    LoadStarted(Url),
    LoadFinished(Url),
    TitleChanged(String),
    Blocked { url: Url, kind: BlockKind },   // navigation, subresource, new window, download
    Crashed,                                // WebContent process died
}

impl WebView {
    pub fn new(
        source: WebSource,
        options: WebViewOptions,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> anyhow::Result<Self>;

    /// Called for every top-level/frame navigation; subresources are governed by the rule list.
    pub fn on_navigation(
        &mut self,
        f: impl Fn(&Url) -> NavigationDecision + 'static,
    );

    pub fn load(&mut self, source: WebSource, cx: &mut Context<Self>);
    pub fn reload(&mut self, cx: &mut Context<Self>);
    /// Keeps app-level bindings (e.g. command palette) ahead of the page.
    pub fn reserve_action<A: Action>(&mut self);
}

impl EventEmitter<WebViewEvent> for WebView {}
impl Focusable for WebView { fn focus_handle(&self, cx: &App) -> FocusHandle; }
impl Render for WebView { /* div().size_full().child(self.native_view.clone()) */ }
```

How it works:
- Construction: `WKWebViewConfiguration` with a fresh `nonPersistentDataStore`, `allowsContentJavaScript = allow_scripts`, a URL scheme handler for gateway loads, then compile and add the WKContentRuleList (block `.*`, `ignore-previous-rules` for `allowed_origin`) before the first load, then wrap the view with `NativeView::new` (`native_view.rs:110`).
- Redraw: none from us. WebKit composites the NSView; GPUI owns its frame, clip, z-order and hidden state from layout.
- Input: AppKit delivers mouse and keys to the WKWebView; NativeView routes by hitbox and FocusHandle. IME comes from WKWebView's own NSTextInputClient (untested).
- Hooks out: navigation delegate maps to `on_navigation`; new-window and download requests are denied and reported as `Blocked`; WebContent termination maps to `Crashed`.
- If Servo is chosen later, the same public surface fits: `new` creates a `WebViewBuilder` on one shared `Servo`, redraw comes from `notify_new_frame_ready` plus `cx.notify()`, input is forwarded from GPUI listeners, and `on_navigation` maps to `request_navigation` plus `load_web_resource`.

## 5. Risks and open questions

- **Cmd-key editing:** Cmd-A failed in both modes. Test with a real Edit menu and real keys. If wry's child-mode `performKeyEquivalent` is the cause, build WKWebView directly with `objc2-web-kit`.
- **Native-mode layout:** the claim that the NativeView frame tracks GPUI bounds rests on child-mode logs and a screenshot; log it for native mode.
- **NativeView provenance:** it is in the gpui-pre fork; whether upstream Zed has or plans it (and Windows/Linux support) is unverified. Botabot could end up maintaining it.
- **NativeView inside gpui-component Dock/Resizable panels and under popovers** (which need `occlude()`) is untested in Botabot's layout.
- **Per-view store separation:** whether two `nonPersistentDataStore` calls are separate is unverified; run a two-view test.
- **Rule-list coverage:** WebRTC ICE/STUN, DNS prefetch, preconnect and service-worker fetches are unverified; keep CSP and possibly a loopback proxy (`with_proxy_config`, macOS 14+) as backstops.
- **Gateway auth:** custom scheme in Rust keeps the Entra token out of the page but changes origin semantics (ES modules, workers, service workers on non-http schemes: unverified). Https with a short-lived cookie is simpler but puts a credential in the page's store.
- **Windows/Linux:** no NativeView; WebView2 airspace behaviour is inferred, not tested; Linux is X11-only with a GTK loop. Plan on the system browser there.
- **Servo, if revisited:** Apple Silicon sandbox (half-wired in 0.9.0), per-view private storage, JS switch, inline SVG fixes, the two crate patches (until mozjs moves to ICU 2.3+), zero-copy needing a GPUI BGRA surface path, and monthly API breaks (pin an LTS). Whether upstream main has work in progress on the sandbox or private storage was not checked.
- **Measurements:** all numbers are single-machine, mostly single runs; wry and Servo startup metrics are not like-for-like; wry RSS deltas use different window sizes; Servo's multiprocess child RSS is unverified.
- **Forge starter:** `package-lock.json` lacks `@rollup/rollup-darwin-arm64`, so Forge-built apps fail `npm run build` on Apple Silicon. Worth its own issue.
