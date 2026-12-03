use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use rquickjs::{Context, Runtime};
use serde::{Deserialize, Serialize};
use url::Url;

use crate::markdown::{Dom, NodeKind};

pub const DEFAULT_MEMORY_LIMIT: usize = 64 * 1024 * 1024;
pub const DEFAULT_STACK_LIMIT: usize = 1024 * 1024;
pub const DEFAULT_TIMEOUT: Duration = Duration::from_secs(5);

#[derive(Debug, Clone, Copy)]
pub struct ChallengeConfig {
    pub memory_limit: usize,
    pub stack_limit: usize,
    pub timeout: Duration,
}

impl Default for ChallengeConfig {
    fn default() -> Self {
        Self {
            memory_limit: DEFAULT_MEMORY_LIMIT,
            stack_limit: DEFAULT_STACK_LIMIT,
            timeout: DEFAULT_TIMEOUT,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChallengeNavigation {
    pub method: String,
    pub url: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub body: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub content_type: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cookie: Option<String>,
}

#[derive(Debug, Serialize)]
struct PageSnapshot {
    url: String,
    forms: Vec<FormSnapshot>,
    elements: Vec<ElementSnapshot>,
    scripts: Vec<String>,
    meta_refresh: Option<String>,
}

#[derive(Debug, Serialize)]
struct FormSnapshot {
    id: String,
    name: String,
    action: String,
    method: String,
    fields: Vec<FieldSnapshot>,
}

#[derive(Debug, Serialize)]
struct FieldSnapshot {
    tag: String,
    id: String,
    name: String,
    field_type: String,
    value: String,
    checked: bool,
    disabled: bool,
}

#[derive(Debug, Serialize)]
struct ElementSnapshot {
    tag: String,
    id: String,
    name: String,
    value: String,
    text: String,
    attrs: Vec<(String, String)>,
}

fn extract_snapshot(page_url: &str, html: &str) -> PageSnapshot {
    let dom = Dom::parse(html);
    let mut forms = Vec::new();
    let mut elements = Vec::new();
    let mut scripts = Vec::new();
    let mut meta_refresh = None;

    for id in dom.iter_preorder(dom.document) {
        let Some(tag) = dom.elem_tag(id) else {
            continue;
        };

        if tag == "script" {
            // Only execute inline scripts (external scripts are blocked offline, matching challenge.mjs).
            if dom.attr(id, "src").is_none() {
                let script_type = dom.attr(id, "type").unwrap_or("").trim();
                let is_js = script_type.is_empty()
                    || script_type.eq_ignore_ascii_case("text/javascript")
                    || script_type.eq_ignore_ascii_case("application/javascript")
                    || script_type.eq_ignore_ascii_case("module");
                if is_js {
                    let body = dom.text_content(id);
                    if !body.trim().is_empty() {
                        scripts.push(body);
                    }
                }
            }
            continue;
        }

        if tag == "meta"
            && meta_refresh.is_none()
            && dom
                .attr(id, "http-equiv")
                .is_some_and(|v| v.eq_ignore_ascii_case("refresh"))
            && let Some(content) = dom.attr(id, "content")
        {
            meta_refresh = parse_meta_refresh_url(content);
        }

        if tag == "form" {
            let mut fields = Vec::new();
            for child in dom.iter_preorder(id) {
                let Some(child_tag) = dom.elem_tag(child) else {
                    continue;
                };
                if matches!(child_tag, "input" | "textarea" | "select" | "button") {
                    let field_type = dom
                        .attr(child, "type")
                        .unwrap_or(if child_tag == "button" {
                            "submit"
                        } else {
                            "text"
                        })
                        .to_ascii_lowercase();
                    let value = if child_tag == "textarea" {
                        dom.text_content(child)
                    } else {
                        dom.attr(child, "value").unwrap_or("").to_string()
                    };
                    fields.push(FieldSnapshot {
                        tag: child_tag.to_string(),
                        id: dom.attr(child, "id").unwrap_or("").to_string(),
                        name: dom.attr(child, "name").unwrap_or("").to_string(),
                        field_type,
                        value,
                        checked: dom.has_attr(child, "checked"),
                        disabled: dom.has_attr(child, "disabled"),
                    });
                }
            }
            forms.push(FormSnapshot {
                id: dom.attr(id, "id").unwrap_or("").to_string(),
                name: dom.attr(id, "name").unwrap_or("").to_string(),
                action: dom.attr(id, "action").unwrap_or("").to_string(),
                method: dom.attr(id, "method").unwrap_or("").to_string(),
                fields,
            });
        }

        if let NodeKind::Element { attrs, .. } = &dom.nodes[id].kind {
            let elem_id = dom.attr(id, "id").unwrap_or("");
            let elem_name = dom.attr(id, "name").unwrap_or("");
            if !elem_id.is_empty() || !elem_name.is_empty() {
                elements.push(ElementSnapshot {
                    tag: tag.to_string(),
                    id: elem_id.to_string(),
                    name: elem_name.to_string(),
                    value: dom.attr(id, "value").unwrap_or("").to_string(),
                    text: dom.text_content(id),
                    attrs: attrs.clone(),
                });
            }
        }
    }

    PageSnapshot {
        url: page_url.to_string(),
        forms,
        elements,
        scripts,
        meta_refresh,
    }
}

fn parse_meta_refresh_url(content: &str) -> Option<String> {
    let lower = content.to_ascii_lowercase();
    let idx = lower.find("url=")?;
    let rest = content[idx + 4..].trim();
    let cleaned = rest.trim_matches('\'').trim_matches('"').trim();
    if cleaned.is_empty() {
        None
    } else {
        Some(cleaned.to_string())
    }
}

/// Runs the page's inline scripts inside a memory- and time-bounded QuickJS
/// sandbox with zero OS, filesystem, process, or network access.
///
/// Returns `Ok(Some(nav))` when scripts (or `<meta http-equiv="refresh">`)
/// trigger a navigation, `Ok(None)` when no navigation happens, or `Err(())`
/// when execution exceeds memory/time limits or crashes.
pub fn run_scripts(
    page_url: &str,
    html: &str,
    config: ChallengeConfig,
) -> Option<ChallengeNavigation> {
    let snapshot = extract_snapshot(page_url, html);
    let snapshot_json = serde_json::to_string(&snapshot).ok()?;

    let runtime = Runtime::new().ok()?;
    runtime.set_memory_limit(config.memory_limit);
    runtime.set_max_stack_size(config.stack_limit);

    let deadline = Instant::now() + config.timeout;
    let timed_out = Arc::new(AtomicBool::new(false));
    let timed_out_flag = timed_out.clone();
    runtime.set_interrupt_handler(Some(Box::new(move || {
        if Instant::now() >= deadline {
            timed_out_flag.store(true, Ordering::Relaxed);
            true
        } else {
            false
        }
    })));

    let context = Context::full(&runtime).ok()?;

    let result_json: Option<String> = context.with(|ctx| {
        let globals = ctx.globals();
        globals.set("__SHARP_SNAPSHOT__", snapshot_json).ok()?;

        // Initialize the sandboxed DOM + browser API shim.
        ctx.eval::<(), _>(DOM_SHIM_JS).ok()?;

        // Execute each inline script cleanly; ignore script exceptions just like browser pages.
        let count: i32 = ctx.eval("__SHARP_SCRIPT_COUNT__").unwrap_or(0);
        for idx in 0..count {
            if timed_out.load(Ordering::Relaxed) {
                return None;
            }
            let _ = ctx.eval::<(), _>(format!("__sharpRunScript({idx})"));
            drain_jobs(&ctx, &timed_out);
            if has_navigation(&ctx) {
                break;
            }
        }

        if !timed_out.load(Ordering::Relaxed) && !has_navigation(&ctx) {
            let _ = ctx.eval::<(), _>("__sharpFireLifecycle()");
            drain_jobs(&ctx, &timed_out);
        }

        // Advance queued setTimeout callbacks within the remaining timeout budget.
        let mut timer_steps = 0usize;
        while !timed_out.load(Ordering::Relaxed) && !has_navigation(&ctx) && timer_steps < 64 {
            let ran: bool = ctx.eval("__sharpRunNextTimer()").unwrap_or(false);
            if !ran {
                break;
            }
            timer_steps += 1;
            drain_jobs(&ctx, &timed_out);
        }

        if timed_out.load(Ordering::Relaxed) {
            return None;
        }

        ctx.eval::<String, _>("__sharpResult()").ok()
    });

    if timed_out.load(Ordering::Relaxed) {
        return None;
    }

    let raw = result_json?;
    let parsed: serde_json::Value = serde_json::from_str(&raw).ok()?;
    let obj = parsed.as_object()?;
    if obj.is_empty() {
        // Check meta refresh fallback when scripts produced no navigation.
        if let Some(refresh_target) = snapshot.meta_refresh
            && let Ok(base) = Url::parse(page_url)
            && let Ok(resolved) = base.join(&refresh_target)
        {
            return Some(ChallengeNavigation {
                method: "GET".to_string(),
                url: resolved.to_string(),
                body: None,
                content_type: None,
                cookie: None,
            });
        }
        return None;
    }

    let nav: ChallengeNavigation = serde_json::from_value(parsed).ok()?;
    Some(nav)
}

fn drain_jobs(ctx: &rquickjs::Ctx<'_>, timed_out: &AtomicBool) {
    for _ in 0..64 {
        if timed_out.load(Ordering::Relaxed) {
            break;
        }
        if ctx.drain_jobs().is_ok() {
            break;
        }
    }
}

fn has_navigation(ctx: &rquickjs::Ctx<'_>) -> bool {
    ctx.eval::<bool, _>("__sharpHasNav()").unwrap_or(false)
}

/// Validates a challenge navigation against same-origin policy and builds
/// `(method, url, body, content_type, cookies)` for the next HTTP round.
pub fn validate_navigation(page_url: &str, nav: ChallengeNavigation) -> Option<ValidatedChallenge> {
    let site = Url::parse(page_url).ok()?;
    let target = Url::parse(&nav.url).ok()?;
    if !matches!(target.scheme(), "http" | "https") {
        return None;
    }
    if target.origin() != site.origin() {
        return None;
    }
    let method = nav.method.to_ascii_uppercase();
    if method.is_empty() {
        return None;
    }
    let cookies = nav
        .cookie
        .unwrap_or_default()
        .split(';')
        .filter_map(|pair| {
            let trimmed = pair.trim();
            if trimmed.is_empty() {
                return None;
            }
            let (name, value) = trimmed.split_once('=').unwrap_or((trimmed, ""));
            let name = name.trim();
            if name.is_empty() {
                None
            } else {
                Some((name.to_string(), value.trim().to_string()))
            }
        })
        .collect();

    Some(ValidatedChallenge {
        method,
        url: target.to_string(),
        body: nav.body,
        content_type: nav.content_type,
        cookies,
    })
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ValidatedChallenge {
    pub method: String,
    pub url: String,
    pub body: Option<String>,
    pub content_type: Option<String>,
    pub cookies: Vec<(String, String)>,
}

const DOM_SHIM_JS: &str = r###"
(() => {
  const snapshot = JSON.parse(globalThis.__SHARP_SNAPSHOT__);
  delete globalThis.__SHARP_SNAPSHOT__;

  let captured = null;
  const cookies = new Map();
  const docListeners = new Map();
  const winListeners = new Map();
  const timers = [];
  let nextTimerId = 1;

  function makeNotCapable(msg) {
    const err = new Error(msg || "Permission denied in sandbox");
    err.name = "NotCapable";
    return err;
  }

  function parseUrl(input, baseStr) {
    let raw = String(input ?? "");
    const base = baseStr ? parseAbsUrl(baseStr) : null;
    if (/^[a-zA-Z][a-zA-Z0-9+.-]*:\/\//.test(raw)) {
      return parseAbsUrl(raw);
    }
    if (!base) {
      throw new TypeError("Invalid URL: " + raw);
    }
    if (raw === "") {
      return { ...base };
    }
    if (raw.startsWith("//")) {
      return parseAbsUrl(base.protocol + raw);
    }
    if (raw.startsWith("#")) {
      return parseAbsUrl(base.origin + base.pathname + base.search + raw);
    }
    if (raw.startsWith("?")) {
      return parseAbsUrl(base.origin + base.pathname + raw);
    }
    if (raw.startsWith("/")) {
      return parseAbsUrl(base.origin + raw);
    }
    const dir = base.pathname.slice(0, base.pathname.lastIndexOf("/") + 1);
    return parseAbsUrl(base.origin + resolveDotSegments(dir + raw));
  }

  function resolveDotSegments(path) {
    const parts = path.split("/");
    const out = [];
    for (const part of parts) {
      if (part === "" || part === ".") {
        if (out.length === 0) out.push("");
      } else if (part === "..") {
        if (out.length > 1) out.pop();
      } else {
        out.push(part);
      }
    }
    if (path.endsWith("/") && out[out.length - 1] !== "") out.push("");
    const res = out.join("/");
    return res.startsWith("/") ? res : "/" + res;
  }

  function parseAbsUrl(raw) {
    const m = /^([a-zA-Z][a-zA-Z0-9+.-]*:)\/\/([^/?#]*)([^?#]*)(\?[^#]*)?(#.*)?$/.exec(raw);
    if (!m) throw new TypeError("Invalid URL: " + raw);
    const protocol = m[1].toLowerCase();
    const host = m[2];
    let hostname = host;
    let port = "";
    if (host.startsWith("[")) {
      const end = host.indexOf("]");
      if (end !== -1) {
        hostname = host.slice(0, end + 1);
        if (host[end + 1] === ":") port = host.slice(end + 2);
      }
    } else {
      const colon = host.lastIndexOf(":");
      if (colon !== -1) {
        hostname = host.slice(0, colon);
        port = host.slice(colon + 1);
      }
    }
    const pathname = m[3] ? resolveDotSegments(m[3]) : "/";
    const search = m[4] || "";
    const hash = m[5] || "";
    const origin = protocol + "//" + host;
    const href = origin + pathname + search + hash;
    return { protocol, host, hostname, port, pathname, search, hash, origin, href };
  }

  class URLSearchParamsShim {
    constructor(init) {
      this._entries = [];
      if (typeof init === "string") {
        const s = init.startsWith("?") ? init.slice(1) : init;
        if (s) {
          for (const pair of s.split("&")) {
            const eq = pair.indexOf("=");
            if (eq === -1) {
              this._entries.push([decodeURIComponent(pair.replace(/\+/g, " ")), ""]);
            } else {
              this._entries.push([
                decodeURIComponent(pair.slice(0, eq).replace(/\+/g, " ")),
                decodeURIComponent(pair.slice(eq + 1).replace(/\+/g, " ")),
              ]);
            }
          }
        }
      } else if (Array.isArray(init)) {
        for (const [k, v] of init) {
          this._entries.push([String(k), String(v)]);
        }
      } else if (init && typeof init === "object") {
        for (const [k, v] of Object.entries(init)) {
          this._entries.push([String(k), String(v)]);
        }
      }
    }
    append(k, v) { this._entries.push([String(k), String(v)]); }
    set(k, v) {
      const key = String(k);
      let set = false;
      this._entries = this._entries.filter(([ek]) => {
        if (ek !== key) return true;
        if (!set) { set = true; return true; }
        return false;
      }).map(([ek, ev]) => (ek === key ? [key, String(v)] : [ek, ev]));
      if (!set) this._entries.push([key, String(v)]);
    }
    get(k) {
      const found = this._entries.find(([ek]) => ek === String(k));
      return found ? found[1] : null;
    }
    has(k) { return this._entries.some(([ek]) => ek === String(k)); }
    delete(k) { this._entries = this._entries.filter(([ek]) => ek !== String(k)); }
    entries() { return this._entries[Symbol.iterator](); }
    [Symbol.iterator]() { return this.entries(); }
    toString() {
      return this._entries
        .map(([k, v]) => encodeURIComponent(k).replace(/%20/g, "+") + "=" + encodeURIComponent(v).replace(/%20/g, "+"))
        .join("&");
    }
  }

  class URLShim {
    constructor(input, base) {
      const p = parseUrl(input, base);
      Object.assign(this, p);
      this.searchParams = new URLSearchParamsShim(this.search);
    }
    toString() { return this.href; }
  }

  function currentCookieHeader() {
    if (cookies.size === 0) return undefined;
    return Array.from(cookies.entries()).map(([k, v]) => `${k}=${v}`).join("; ");
  }

  function recordNavigation(method, targetUrl, body, contentType) {
    if (captured) return;
    const resolved = parseUrl(targetUrl, snapshot.url);
    captured = { method: String(method || "GET").toUpperCase(), url: resolved.href };
    const cookieHeader = currentCookieHeader();
    if (cookieHeader) captured.cookie = cookieHeader;
    if (body !== undefined && body !== null) captured.body = String(body);
    if (contentType) captured.content_type = String(contentType);
  }

  const baseParsed = parseUrl(snapshot.url);

  const locationObj = {
    protocol: baseParsed.protocol,
    host: baseParsed.host,
    hostname: baseParsed.hostname,
    port: baseParsed.port,
    pathname: baseParsed.pathname,
    search: baseParsed.search,
    hash: baseParsed.hash,
    origin: baseParsed.origin,
    get href() { return baseParsed.href; },
    set href(val) { recordNavigation("GET", val); },
    assign(val) { recordNavigation("GET", val); },
    replace(val) { recordNavigation("GET", val); },
    reload() { recordNavigation("GET", baseParsed.href); },
    toString() { return baseParsed.href; },
  };

  function makeElement(info) {
    const attrMap = new Map(info.attrs || []);
    if (info.id) attrMap.set("id", info.id);
    if (info.name) attrMap.set("name", info.name);
    const el = {
      tagName: (info.tag || "div").toUpperCase(),
      id: info.id || "",
      name: info.name || "",
      type: info.field_type || "",
      value: info.value || "",
      checked: Boolean(info.checked),
      disabled: Boolean(info.disabled),
      textContent: info.text || "",
      innerText: info.text || "",
      innerHTML: info.text || "",
      style: {},
      children: [],
      getAttribute(k) {
        const key = String(k).toLowerCase();
        if (key === "value") return this.value;
        if (key === "name") return this.name || null;
        if (key === "id") return this.id || null;
        return attrMap.has(key) ? attrMap.get(key) : null;
      },
      setAttribute(k, v) {
        const key = String(k).toLowerCase();
        const val = String(v);
        attrMap.set(key, val);
        if (key === "value") this.value = val;
        if (key === "name") this.name = val;
        if (key === "id") this.id = val;
        if (key === "action") this.action = val;
        if (key === "method") this._rawMethod = val;
      },
      appendChild(child) { this.children.push(child); return child; },
      addEventListener() {},
      removeEventListener() {},
    };
    return el;
  }

  const allElementsById = new Map();
  const allElementsByName = new Map();
  const allElements = [];

  function registerElement(el) {
    allElements.push(el);
    if (el.id) allElementsById.set(el.id, el);
    if (el.name) {
      if (!allElementsByName.has(el.name)) allElementsByName.set(el.name, []);
      allElementsByName.get(el.name).push(el);
    }
  }

  const formsList = [];
  for (const formInfo of snapshot.forms || []) {
    const formEl = makeElement({
      tag: "form",
      id: formInfo.id,
      name: formInfo.name,
      attrs: [["action", formInfo.action], ["method", formInfo.method]],
    });
    formEl.action = formInfo.action || "";
    formEl._rawMethod = formInfo.method || "";
    Object.defineProperty(formEl, "method", {
      get() {
        const m = String(this._rawMethod || "").toLowerCase();
        return m === "post" || m === "dialog" ? m : "get";
      },
      set(v) { this._rawMethod = String(v || ""); },
    });

    const fields = [];
    for (const f of formInfo.fields || []) {
      const fieldEl = makeElement(f);
      fields.push(fieldEl);
      registerElement(fieldEl);
    }

    const elementsCollection = fields.slice();
    elementsCollection.namedItem = (name) => fields.find((f) => f.name === name || f.id === name) || null;
    for (const f of fields) {
      if (f.name && !(f.name in elementsCollection)) elementsCollection[f.name] = f;
      if (f.id && !(f.id in elementsCollection)) elementsCollection[f.id] = f;
    }
    formEl.elements = elementsCollection;

    const doSubmit = () => {
      const method = formEl.method.toUpperCase();
      const params = new URLSearchParamsShim();
      for (const f of fields) {
        if (f.disabled || !f.name) continue;
        if ((f.type === "checkbox" || f.type === "radio") && !f.checked) continue;
        if (f.type === "submit" || f.type === "button" || f.type === "reset") continue;
        params.append(f.name, f.value ?? "");
      }
      const encoded = params.toString();
      const target = parseUrl(formEl.action || "", snapshot.url);
      if (method === "POST") {
        recordNavigation("POST", target.href, encoded, "application/x-www-form-urlencoded");
      } else {
        const baseNoQuery = target.origin + target.pathname;
        const url = encoded ? `${baseNoQuery}?${encoded}` : baseNoQuery;
        recordNavigation("GET", url);
      }
    };
    formEl.submit = doSubmit;
    formEl.requestSubmit = doSubmit;

    formsList.push(formEl);
    registerElement(formEl);
  }

  for (const elemInfo of snapshot.elements || []) {
    if (!elemInfo.id || !allElementsById.has(elemInfo.id)) {
      registerElement(makeElement(elemInfo));
    }
  }

  function addListener(map, type, fn) {
    if (typeof fn !== "function") return;
    const key = String(type);
    if (!map.has(key)) map.set(key, []);
    map.get(key).push(fn);
  }

  function dispatchListeners(map, type, evt) {
    const list = map.get(String(type)) || [];
    for (const fn of list.slice()) {
      try { fn(evt); } catch {}
    }
  }

  class EventShim {
    constructor(type, opts) {
      this.type = String(type);
      this.bubbles = Boolean(opts && opts.bubbles);
      this.cancelable = Boolean(opts && opts.cancelable);
      this.defaultPrevented = false;
    }
    preventDefault() { this.defaultPrevented = true; }
    stopPropagation() {}
  }

  const documentObj = {
    URL: snapshot.url,
    documentURI: snapshot.url,
    domain: baseParsed.hostname,
    readyState: "loading",
    forms: formsList,
    location: locationObj,
    body: makeElement({ tag: "body" }),
    head: makeElement({ tag: "head" }),
    documentElement: makeElement({ tag: "html" }),
    get cookie() {
      return Array.from(cookies.entries()).map(([k, v]) => `${k}=${v}`).join("; ");
    },
    set cookie(val) {
      const raw = String(val ?? "");
      const first = raw.split(";")[0] || "";
      const eq = first.indexOf("=");
      if (eq !== -1) {
        const k = first.slice(0, eq).trim();
        const v = first.slice(eq + 1).trim();
        if (k) cookies.set(k, v);
      }
    },
    getElementById(id) { return allElementsById.get(String(id)) || null; },
    getElementsByName(name) { return (allElementsByName.get(String(name)) || []).slice(); },
    getElementsByTagName(tag) {
      const upper = String(tag).toUpperCase();
      return allElements.filter((el) => upper === "*" || el.tagName === upper);
    },
    querySelector(sel) {
      const s = String(sel).trim();
      if (s.startsWith("#")) return allElementsById.get(s.slice(1)) || null;
      const nameMatch = /^\[name=["']?([^"'\]]+)["']?\]$/.exec(s);
      if (nameMatch) return (allElementsByName.get(nameMatch[1]) || [])[0] || null;
      if (s === "form") return formsList[0] || null;
      const upper = s.toUpperCase();
      return allElements.find((el) => el.tagName === upper) || null;
    },
    querySelectorAll(sel) {
      const one = this.querySelector(sel);
      return one ? [one] : [];
    },
    createElement(tag) { return makeElement({ tag }); },
    addEventListener(type, fn) { addListener(docListeners, type, fn); },
    removeEventListener() {},
    dispatchEvent(evt) { dispatchListeners(docListeners, evt.type, evt); return true; },
  };

  function atobShim(input) {
    const chars = "ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/=";
    const str = String(input).replace(/[\t\n\f\r ]+/g, "");
    let output = "";
    for (let i = 0; i < str.length; ) {
      const enc1 = chars.indexOf(str.charAt(i++));
      const enc2 = chars.indexOf(str.charAt(i++));
      const enc3 = chars.indexOf(str.charAt(i++));
      const enc4 = chars.indexOf(str.charAt(i++));
      const chr1 = (enc1 << 2) | (enc2 >> 4);
      const chr2 = ((enc2 & 15) << 4) | (enc3 >> 2);
      const chr3 = ((enc3 & 3) << 6) | enc4;
      output += String.fromCharCode(chr1);
      if (enc3 !== 64 && enc3 !== -1) output += String.fromCharCode(chr2);
      if (enc4 !== 64 && enc4 !== -1) output += String.fromCharCode(chr3);
    }
    return output;
  }

  function btoaShim(input) {
    const chars = "ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/=";
    const str = String(input);
    let output = "";
    for (let i = 0; i < str.length; ) {
      const c1 = str.charCodeAt(i++);
      const c2 = str.charCodeAt(i++);
      const c3 = str.charCodeAt(i++);
      const e1 = c1 >> 2;
      const e2 = ((c1 & 3) << 4) | (c2 >> 4);
      let e3 = ((c2 & 15) << 2) | (c3 >> 6);
      let e4 = c3 & 63;
      if (Number.isNaN(c2)) { e3 = 64; e4 = 64; }
      else if (Number.isNaN(c3)) { e4 = 64; }
      output += chars.charAt(e1) + chars.charAt(e2) + chars.charAt(e3) + chars.charAt(e4);
    }
    return output;
  }

  class TextEncoderShim {
    encode(str) {
      const s = unescape(encodeURIComponent(String(str ?? "")));
      const arr = new Uint8Array(s.length);
      for (let i = 0; i < s.length; i++) arr[i] = s.charCodeAt(i);
      return arr;
    }
  }

  class TextDecoderShim {
    decode(buf) {
      const arr = buf instanceof Uint8Array ? buf : new Uint8Array(buf || 0);
      let bin = "";
      for (let i = 0; i < arr.length; i++) bin += String.fromCharCode(arr[i]);
      try { return decodeURIComponent(escape(bin)); } catch { return bin; }
    }
  }

  globalThis.window = globalThis;
  globalThis.self = globalThis;
  globalThis.document = documentObj;
  globalThis.location = locationObj;
  globalThis.navigator = {
    userAgent: "Mozilla/5.0 (Macintosh; Intel Mac OS X 10_15_7) AppleWebKit/605.1.15 (KHTML, like Gecko) Version/18.5 Safari/605.1.15",
    language: "en-US",
    languages: ["en-US", "en"],
    platform: "MacIntel",
    cookieEnabled: true,
    webdriver: false,
  };
  globalThis.screen = { width: 1440, height: 900, availWidth: 1440, availHeight: 875, colorDepth: 24 };
  globalThis.history = { length: 1, pushState() {}, replaceState() {}, back() {}, forward() {} };
  globalThis.Event = EventShim;
  globalThis.URL = URLShim;
  globalThis.URLSearchParams = URLSearchParamsShim;
  globalThis.atob = atobShim;
  globalThis.btoa = btoaShim;
  globalThis.TextEncoder = TextEncoderShim;
  globalThis.TextDecoder = TextDecoderShim;
  globalThis.console = { log() {}, warn() {}, error() {}, info() {}, debug() {} };
  globalThis.addEventListener = (type, fn) => addListener(winListeners, type, fn);
  globalThis.removeEventListener = () => {};
  globalThis.dispatchEvent = (evt) => { dispatchListeners(winListeners, evt.type, evt); return true; };

  globalThis.setTimeout = (fn, delay, ...args) => {
    const id = nextTimerId++;
    const cb = typeof fn === "function" ? () => fn(...args) : () => (0, eval)(String(fn));
    timers.push({ id, delay: Math.max(0, Number(delay) || 0), cb });
    return id;
  };
  globalThis.clearTimeout = (id) => {
    const idx = timers.findIndex((t) => t.id === id);
    if (idx !== -1) timers.splice(idx, 1);
  };
  globalThis.setInterval = () => 0;
  globalThis.clearInterval = () => {};

  // Network and host APIs are strictly unavailable inside the sandbox.
  globalThis.fetch = () => Promise.reject(makeNotCapable("network access is disabled"));
  globalThis.XMLHttpRequest = class {
    open() { throw makeNotCapable("network access is disabled"); }
    send() { throw makeNotCapable("network access is disabled"); }
  };

  const scripts = snapshot.scripts || [];
  globalThis.__SHARP_SCRIPT_COUNT__ = scripts.length;
  globalThis.__sharpRunScript = (idx) => {
    (0, eval)(scripts[idx]);
  };
  globalThis.__sharpFireLifecycle = () => {
    documentObj.readyState = "interactive";
    dispatchListeners(docListeners, "DOMContentLoaded", new EventShim("DOMContentLoaded", { bubbles: true }));
    documentObj.readyState = "complete";
    dispatchListeners(winListeners, "load", new EventShim("load"));
    if (typeof globalThis.onload === "function") {
      try { globalThis.onload(new EventShim("load")); } catch {}
    }
  };
  globalThis.__sharpRunNextTimer = () => {
    if (timers.length === 0) return false;
    timers.sort((a, b) => a.delay - b.delay || a.id - b.id);
    const next = timers.shift();
    try { next.cb(); } catch {}
    return true;
  };
  globalThis.__sharpHasNav = () => captured !== null;
  globalThis.__sharpResult = () => JSON.stringify(captured || {});
})();
"###;
