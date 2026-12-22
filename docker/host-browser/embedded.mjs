import { randomUUID } from 'node:crypto';
import { pathToFileURL } from 'node:url';

// Only trusted view pipes call this module. No CDP method or session comes from a view record.
export const MAX_VIEW_CONTROL = 8192;
const MAX_JPEG = 4 * 1024 * 1024;
const CEF_TARGET = 'cef-page';
const CEF_SESSION = 'cef-private';
const CEF_METHODS = new Set([
  'Page.enable', 'Page.getFrameTree', 'Page.getLayoutMetrics', 'Page.createIsolatedWorld',
  'Page.addScriptToEvaluateOnNewDocument', 'Page.captureScreenshot',
  'Runtime.evaluate', 'Runtime.enable', 'Runtime.disable', 'Network.enable', 'Network.disable',
  'Input.dispatchMouseEvent', 'Input.dispatchKeyEvent', 'Input.insertText',
]);
const CEF_EVENTS = new Set([
  'Page.frameNavigated', 'Page.navigatedWithinDocument', 'Page.frameAttached', 'Page.frameDetached',
  'Runtime.executionContextsCleared', 'Runtime.executionContextCreated', 'Runtime.executionContextDestroyed',
  'Runtime.consoleAPICalled', 'Runtime.exceptionThrown', 'Network.requestWillBeSent',
  'Network.responseReceived', 'Network.loadingFailed', 'Network.loadingFinished',
]);
const MAX_TABS = 12;
const MAX_CONTROL_QUEUE = 128;
const STREAM_INTERVAL_MS = 1000 / 30;
let nextCaptureDiagnostic = -Infinity;
function captureFailed() {
  const now = performance.now();
  if (now < nextCaptureDiagnostic) return;
  nextCaptureDiagnostic = now + 30_000;
  console.error('CAPTURE_FAILED');
}
const fields = {
  frame: ['width', 'height'], probe: ['width', 'height'], select: ['target'], new: [], close: ['target'], navigate: ['target', 'url'],
  initialnavigate: ['url'], stream: ['width', 'height', 'captureId'], unstream: [],
  annotationlive: ['width', 'height', 'captureId'],
  annotationoverlay: ['pins', 'hits', 'active'],
  annotationhit: ['target', 'id', 'revision', 'x', 'y', 'pin'],
  annotationcapture: ['target', 'id', 'revision', 'pins'],
  annotationcheck: ['target', 'id', 'revision'],
  annotationreflow: ['target', 'id', 'revision', 'pins', 'hits'],
  back: ['target'], forward: ['target'], reload: ['target'], click: ['target', 'x', 'y'], move: ['target', 'x', 'y'],
  agentgrant: ['target', 'origin', 'epoch', 'grant'], agentstop: [],
  agentrequest: ['target', 'origin', 'grant', 'sequence', 'request'],
  agentclick: ['target', 'origin', 'grant', 'sequence', 'x', 'y'],
  agentmove: ['target', 'origin', 'grant', 'sequence', 'x', 'y'],
  wheel: ['target', 'x', 'y', 'dx', 'dy'], text: ['target', 'text'], key: ['target', 'key', 'modifiers'],
};
const virtualKeys = new Map(Object.entries({ Backspace: 8, Tab: 9, Enter: 13, Escape: 27, ' ': 32,
  PageUp: 33, PageDown: 34, End: 35, Home: 36, ArrowLeft: 37, ArrowUp: 38, ArrowRight: 39, ArrowDown: 40,
  Insert: 45, Delete: 46, Shift: 16, Control: 17, Alt: 18, Meta: 91, CapsLock: 20 }));
for (let i = 1; i <= 24; i++) virtualKeys.set(`F${i}`, 111 + i);

const integer = (value, min, max) => Number.isInteger(value) && value >= min && value <= max;
const validAnnotationId = id => integer(id, 1, Number.MAX_SAFE_INTEGER);
const validAnnotationPins = pins => Array.isArray(pins) && pins.length > 0 && pins.length <= 8 &&
  new Set(pins).size === pins.length && pins.every(pin => integer(pin, 1, 8));
const validOrderedPairs = (pins, hits) => Array.isArray(pins) && pins.length <= 8 &&
  pins.every((pin, i) => integer(pin, 1, 8) && (!i || pins[i - 1] < pin)) &&
  Array.isArray(hits) && hits.length === pins.length && hits.every(validAnnotationId);
const validReflow = (pins, hits) => validOrderedPairs(pins, hits) && pins.length > 0;
const targetId = value => typeof value === 'string' && value.length > 0 && value.length <= 64;
const validViewport = ({ width, height }) => integer(width, 32, 8192) && integer(height, 32, 8192) &&
  width * height <= 16_777_216;
const MAX_RASTER_AREA = 1920 * 1080;
const validRaster = (width, height) => integer(width, 1, 2560) && integer(height, 1, 2560) && width * height <= MAX_RASTER_AREA;
function fitsRaster(width, height, w, h) {
  return validRaster(w, h) && w <= width && h <= height &&
    Math.abs(w * height - h * width) <= 2 * Math.max(width, height);
}
function rasterLimit(width, height) {
  const scale = Math.min(1, 2560 / Math.max(width, height), Math.sqrt(MAX_RASTER_AREA / (width * height)));
  const maxWidth = Math.max(1, Math.floor(width * scale)), maxHeight = Math.max(1, Math.floor(height * scale));
  return { maxWidth, maxHeight, scale: Math.min(maxWidth / width, maxHeight / height) };
}
const grantId = value => typeof value === 'string' && /^[a-zA-Z0-9_-]{1,128}$/.test(value);
const inside = (seen, x, y) => Number.isFinite(x) && x >= 0 && x < seen?.width &&
  Number.isFinite(y) && y >= 0 && y < seen?.height;
const compatibleDelta = (a, b) => a === 0 || b === 0 || Math.sign(a) === Math.sign(b);

function httpUrl(value, strip = false) {
  if (typeof value !== 'string') return '';
  const url = URL.parse(value);
  if (!url || !['http:', 'https:'].includes(url.protocol)) return '';
  if (!strip && (url.username || url.password)) return '';
  url.username = url.password = '';
  return url.href.length <= 2048 ? url.href : '';
}

function httpOrigin(value) {
  const url = typeof value === 'string' ? URL.parse(value) : null;
  return url && ['http:', 'https:'].includes(url.protocol) ? url.origin : undefined;
}

function keyEvent(key, modifiers) {
  if (typeof key !== 'string' || !integer(modifiers, 0, 15)) return;
  const printable = [...key].length === 1 && !/[\p{Cc}\p{Cs}]/u.test(key);
  if (!printable && !virtualKeys.has(key)) return;
  const text = modifiers & 7 ? '' : key === 'Enter' ? '\r' : printable ? key : '';
  const windowsVirtualKeyCode = virtualKeys.get(key) ?? (/^[a-z0-9]$/i.test(key) ? key.toUpperCase().charCodeAt(0) : 0);
  return { key, modifiers, text, windowsVirtualKeyCode };
}

const title = value => [...value].slice(0, 96).join('');
const MAX_AGENT_RESULT = 524288;
const AGENT_INPUT_MS = 1000;
const MAX_EVENTS = 100;
const argumentTypes = new Set(['object', 'function', 'undefined', 'string', 'number', 'boolean', 'symbol', 'bigint']);
const errorTypes = new Set(['Error', 'TypeError', 'ReferenceError', 'SyntaxError', 'RangeError', 'URIError', 'EvalError', 'AggregateError']);
const resourceTypes = new Set(['Document', 'Stylesheet', 'Image', 'Media', 'Font', 'Script', 'XHR', 'Fetch', 'EventSource', 'WebSocket', 'Manifest', 'Preflight']);
const agentKeys = new Set('Enter Tab Escape Backspace Delete ArrowUp ArrowDown ArrowLeft ArrowRight Home End PageUp PageDown'.split(' '));
// No attribute, pseudo, escape, or sibling selectors: they can test undisclosed DOM state.
const ident = '[\\p{L}_][\\p{L}\\p{N}_-]*';
const simple = `(?:${ident}(?:[.#]${ident})*|(?:[.#]${ident})+)`;
const safeSelector = new RegExp(`^${simple}(?:(?: *> *| +)${simple})*$`, 'u');
const exact = (object, keys) => object && typeof object === 'object' && !Array.isArray(object) &&
  Object.keys(object).length === keys.length && keys.every(key => Object.hasOwn(object, key));
const bytes = (value, limit) => typeof value === 'string' && Buffer.byteLength(value) <= limit;
function validRequest(request) {
  const { kind, selector, text, key, dx, dy } = request ?? {};
  switch (kind) {
    case 'screenshot': case 'console': case 'network': return exact(request, ['kind']);
    case 'dom': if (exact(request, ['kind'])) return true;
    // falls through
    case 'css': return exact(request, ['kind', 'selector']) && bytes(selector, 256) &&
      safeSelector.test(selector) && selector.trim() === selector;
    case 'text': return exact(request, ['kind', 'text']) && bytes(text, 1024);
    case 'key': return exact(request, ['kind', 'key']) && agentKeys.has(key);
    case 'scroll': return exact(request, ['kind', 'dx', 'dy']) && integer(dx, -4096, 4096) && integer(dy, -4096, 4096);
    default: return false;
  }
}

// Free-form page text cannot be classified perfectly. Drop entire suspect strings, not just the matched token.
function safeText(value) {
  return typeof value === 'string' && value.length <= 512 &&
    !/[?#@=/%\\\\\p{Cc}\p{Cf}]|(?:secret|token|auth|password|credential|cookie|bearer|api.?key|session.?id|private)|[\w+-]{24}/iu.test(value)
    ? value : '[redacted]';
}
const escapeHtml = text => text.replace(/[&<>]/g, ch => ({ '&': '&amp;', '<': '&lt;', '>': '&gt;' })[ch]);
const inspectionFailed = Object.freeze({ error: 'Browser request could not be completed' });

const INSPECTION_WORLD = 'ddg-agent-inspection';
const privateNodes = 'form,fieldset,label,input,textarea,select,option,output,iframe,frame,object,embed,portal,fencedframe,canvas,svg,math,video,audio,img,picture,script,style,template,noscript,[contenteditable],[data-private],[data-sensitive],[data-secret],[data-ddg-private],[hidden],[inert],[aria-hidden="true"],[role="textbox"],[role="combobox"],[role="searchbox"],[role="spinbutton"]';

// Start before the page can accept edits, even when the agent hasn't bound its new scope yet.
function watchEdits(privateNodes) {
  if (self !== top || globalThis.ddgEditWatch) return;
  globalThis.ddgEditWatch = { sensitive: false };
  const markEdit = event => {
    if (event.isTrusted && event.target instanceof Element && event.target.closest(privateNodes)) globalThis.ddgEditWatch.sensitive = true;
  };
  addEventListener('beforeinput', markEdit, true);
  addEventListener('input', markEdit, true);
  addEventListener('change', markEdit, true);
}

// Stringified into a main-frame isolated world. No user string is executable program text.
function inspectPage(origin, kind, selector, point, privateNodes, requireWatch) {
  if (self !== top || self.origin !== origin || location.origin !== origin || document.visibilityState !== 'visible' ||
      (requireWatch && !globalThis.ddgEditWatch)) return null;
  const frameNodes = 'iframe,frame,object,embed,portal,fencedframe';
  if (kind === 'input') {
    // Do not route input through nested browsing contexts or opaque/shadow hit-test surfaces.
    const node = point ? document.elementFromPoint(...point) : document.activeElement;
    return !!node && !document.querySelector(frameNodes) && (point || document.hasFocus()) && !node.closest(frameNodes) && !node.shadowRoot &&
      !node.localName.includes('-') && !node.hasAttribute('is');
  }
  const tags = new Set('html body main section article header footer nav aside div ul ol li dl dt dd a button span p h1 h2 h3 h4 h5 h6 strong em small b i u s pre code blockquote mark time figure figcaption table caption thead tbody tfoot tr th td br hr'.split(' '));
  const width = innerWidth, height = innerHeight;
  const visible = rect => rect.width > 0 && rect.height > 0 && rect.right > 0 && rect.bottom > 0 && rect.left < width && rect.top < height;
  const allowed = node => {
    if (!node || node.closest(privateNodes) || document.designMode !== 'off') return false;
    for (; node; node = node.parentElement) {
      if (!tags.has(node.localName) || node.namespaceURI !== 'http://www.w3.org/1999/xhtml' || node.shadowRoot || node.hasAttribute('is')) return false;
      const css = getComputedStyle(node);
      if (css.visibility !== 'visible' || css.display === 'none' || Number(css.opacity) < 0.1 ||
          css.contentVisibility === 'hidden' || css.filter !== 'none' || css.clipPath !== 'none' || css.maskImage !== 'none') return false;
    }
    return true;
  };
  // A clipped/covered node's text must not be disclosed by the DOM or screenshot projection.
  const exposed = (rect, node) => {
    if (!visible(rect)) return false;
    const left = Math.max(rect.left, 0), right = Math.min(rect.right, width);
    const top = Math.max(rect.top, 0), bottom = Math.min(rect.bottom, height);
    const hit = document.elementsFromPoint((left + right) / 2, (top + bottom) / 2)[0];
    return hit === node || (hit && node.contains(hit));
  };
  // A page can mirror a value into public-looking text. Without provenance, return only its structure.
  const structuralOnly = !!(!globalThis.ddgEditWatch || globalThis.ddgEditWatch.sensitive ||
    location.search || location.hash || document.querySelector(
    'form,input,textarea,select,[contenteditable],[data-private],[data-sensitive],[data-secret],[data-ddg-private]'));
  const allElements = !structuralOnly && kind !== 'css' ? document.querySelectorAll('*') : [];
  const canReadText = !structuralOnly && allElements.length <= 2048 && !Array.from(allElements).some(node =>
    ['::before', '::after'].some(part => !['none', 'normal'].includes(getComputedStyle(node, part).content)));
  const enclosing = (outer, inner) => outer.left <= inner.left && outer.top <= inner.top &&
    outer.right >= inner.right && outer.bottom >= inner.bottom;
  const overlaps = (a, b) => a.left < b.right && a.right > b.left && a.top < b.bottom && a.bottom > b.top;
  const textVisible = (box, node) => {
    if (box.width <= 0 || box.height <= 0 || box.left < 0 || box.top < 0 || box.right > width || box.bottom > height) return false;
    for (let ancestor = node; ancestor; ancestor = ancestor.parentElement) {
      const style = getComputedStyle(ancestor);
      if (style.overflowX !== 'visible' || style.overflowY !== 'visible') {
        const bounds = ancestor.getBoundingClientRect();
        const left = bounds.left + ancestor.clientLeft, top = bounds.top + ancestor.clientTop;
        if (!enclosing({ left, top, right: left + ancestor.clientWidth, bottom: top + ancestor.clientHeight }, box)) return false;
      }
      if (style.textOverflow !== 'clip' || style.clip !== 'auto' || style.transform !== 'none' || style.rotate !== 'none') return false;
    }
    // Hit testing ignores pointer-events:none and samples only points. Reject overlapping unrelated boxes too.
    for (const other of allElements) {
      if (other === node || other.contains(node)) continue;
      if (overlaps(other.getBoundingClientRect(), box)) return false;
    }
    return exposed(box, node);
  };
  const root = selector ? [...document.querySelectorAll(selector)].find(node => allowed(node) && exposed(node.getBoundingClientRect(), node)) : document.body;
  if (!root || !allowed(root)) return null;
  const bounds = r => [r.left, r.top, r.width, r.height].map(n => Math.round(n));
  const color = value => /^rgba?\([\d., ]+\)$/.test(value) ? value : undefined;
  if (kind === 'css') {
    const css = getComputedStyle(root);
    return { bounds: bounds(root.getBoundingClientRect()), color: color(css.color), backgroundColor: color(css.backgroundColor),
      display: css.display, position: css.position, fontSize: css.fontSize, fontWeight: css.fontWeight,
      lineHeight: css.lineHeight, opacity: Number(css.opacity) };
  }
  const walk = document.createTreeWalker(root, NodeFilter.SHOW_ELEMENT, {
    acceptNode: node => allowed(node) ? NodeFilter.FILTER_ACCEPT : NodeFilter.FILTER_REJECT,
  });
  const elements = [];
  const range = document.createRange();
  let remaining = canReadText ? 16_384 : 0;
  for (let node = root, i = 0; node && i < 256; node = walk.nextNode(), i++) {
    const rect = node.getBoundingClientRect();
    if (!visible(rect)) continue;
    const css = getComputedStyle(node);
    const text = [];
    // Read only direct rendered text, never textContent/innerHTML, attributes or form properties.
    if (remaining && css.pointerEvents !== 'none' && css.webkitTextSecurity === 'none' && Number.parseFloat(css.fontSize) >= 6 &&
        color(css.webkitTextFillColor) && !css.webkitTextFillColor.startsWith('rgba(') && css.textIndent === '0px') {
      for (let child = node.firstChild, j = 0; child && j < 64; child = child.nextSibling, j++) {
        if (child.nodeType !== Node.TEXT_NODE || child.length > Math.min(512, remaining) || !child.data.trim()) continue;
        range.selectNode(child);
        const box = range.getBoundingClientRect();
        if (textVisible(box, node) && [...range.getClientRects()].every(r => textVisible(r, node))) {
          text.push([child.data.replace(/\s+/g, ' ').trim(), bounds(box)]);
          remaining -= child.length;
        }
      }
    }
    const id = kind === 'dom' && !structuralOnly && /^[a-zA-Z_][a-zA-Z_-]{0,22}$/.test(node.id) &&
      document.getElementById(node.id) === node ? node.id : undefined;
    elements.push({ tag: node.localName, id, bounds: bounds(rect), text, backgroundColor: color(css.backgroundColor),
      color: color(css.color), fontSize: Number.parseFloat(css.fontSize), fontWeight: Number(css.fontWeight) });
  }
  return { width, height, elements };
}

// Native captures only in the current top-level document. Never read text, values, URLs in
// attributes, hidden subtrees, or framework internals into the annotation metadata.
function annotationPage(command, args, blocked) {
  if (self !== top || (!args.frozen && document.visibilityState !== 'visible') || document.designMode !== 'off') return null;
  const url = new URL(location.href);
  if (!['https:', 'http:'].includes(url.protocol)) return null;
  url.username = url.password = url.search = url.hash = '';
  if (url.pathname.split('/').some(part => part.length > 64 || /(?:token|secret|credential|session|password|[a-z\d_-]{24}|%)/i.test(part))) url.pathname = '/';
  if (url.href.length > 2048) return null;
  if (globalThis.ddgNativeAnnotationKey !== args.key) {
    if (command !== 'hit') return null;
    globalThis.ddgNativeAnnotations = new Map();
    if (args.live) globalThis.ddgNativeAnnotationCandidates = new Map();
    globalThis.ddgNativeAnnotationKey = args.key;
  }
  const tagged = globalThis.ddgNativeAnnotations;
  const ident = value => /^[a-z_][a-z0-9_-]{0,47}$/i.test(value) &&
    !/(?:password|secret|credential|token|session|private|cookie|bearer)|[a-z0-9]{24}/i.test(value);
  function geometry(node, onScreen) {
    if (!node?.isConnected || node.getRootNode() !== document || node.closest(blocked) ||
        node.namespaceURI !== 'http://www.w3.org/1999/xhtml') return null;
    const rect = node.getBoundingClientRect();
    const bounds = [rect.left, rect.top, rect.width, rect.height].map(Math.round);
    if (bounds[2] <= 0 || bounds[3] <= 0 || bounds.some(n => !Number.isFinite(n) || Math.abs(n) > 16384) ||
        (onScreen && (rect.right <= 0 || rect.bottom <= 0 || rect.left >= innerWidth || rect.top >= innerHeight))) return null;
    const css = getComputedStyle(node);
    if (css.visibility !== 'visible' || css.display === 'none' || Number(css.opacity) === 0) return null;
    return { bounds, css, rect };
  }
  function describe(node, measured = geometry(node, true)) {
    if (!measured) return null;
    const { bounds, css } = measured;
    const tag = node.localName;
    if (!ident(tag)) return null;
    const id = ident(node.id) ? node.id : '';
    const classes = Array.from({ length: Math.min(node.classList.length, 12) }, (_, i) => node.classList.item(i)).filter(ident);
    const path = [];
    for (let el = node; el; el = el.parentElement) {
      if (!ident(el.localName) || path.length >= 12) return null;
      let index = 1;
      for (let prev = el.previousElementSibling; prev; prev = prev.previousElementSibling) {
        if (++index > 2048) return null;
      }
      path.unshift(`${el.localName}:nth-child(${index})`);
    }
    const styles = {};
    for (const prop of ['fontFamily','fontSize','fontWeight','lineHeight','letterSpacing','color','backgroundColor',
      'padding','margin','gap','width','height','display','position','boxSizing','flexDirection','justifyContent','alignItems']) {
      const value = css[prop];
      if (/^[a-z0-9 #,.%()"'-]{1,160}$/i.test(value) && !/(?:url|secret|token|credential|password)/i.test(value)) styles[prop] = value;
    }
    const component = node.getAttribute('data-component');
    const file = node.getAttribute('data-source');
    const source = file && file.length <= 160 && /^(?:[\w-]+\/)*[\w.-]+\.(?:tsx?|jsx?|vue|svelte|html|css)$/.test(file) &&
      !/(?:secret|password|private|credential|token)/i.test(file) ? file : undefined;
    return { tag, id, classes, selector: path.join(' > '), bounds, styles, source,
      component: component && ident(component) ? component : undefined,
      html: `<${tag}${id ? ` id="${id}"` : ''}${classes.length ? ` class="${classes.join(' ')}"` : ''}></${tag}>` };
  }
  if (command === 'hit') {
    const node = document.elementFromPoint(args.x, args.y);
    const hit = describe(node);
    if (hit && args.pin) {
      // Native sync acknowledges the hit only after the worker's post-hit geometry guard.
      const pending = args.live ? (globalThis.ddgNativeAnnotationCandidates ??= new Map()) : tagged;
      pending.set(args.pin, { id: args.id, scope: args.scope, ref: new WeakRef(node) });
    }
    return hit;
  }
  if (command === 'reflow') {
    // Migration is possible only with the original hit for this pin, even across skipped captures.
    const bounds = args.pins.map((pin, i) => {
      const entry = tagged.get(pin);
      if (entry?.id !== args.hits[i]) return null;
      const measured = geometry(entry.ref.deref(), false);
      entry.scope = args.scope;
      return measured?.bounds ?? null;
    });
    return { viewport: [innerWidth, innerHeight], bounds };
  }
  if (args.live && (globalThis.ddgNativeAnnotationOverlay?.key !== args.key || tagged.size > args.pins.length)) return null;
  const marks = [], clips = [];
  for (const pin of args.pins) {
    const entry = tagged.get(pin);
    const node = entry?.scope === args.scope && entry.ref.deref();
    const measured = geometry(node, false);
    const mark = describe(node, measured);
    if (!mark || !node.checkVisibility({ opacityProperty: true, contentVisibilityAuto: true })) return { failed_pin: pin };
    marks.push(mark);
    const [x, y, w, h] = mark.bounds.map(n => Math.round(n * args.zoom));
    if (w <= 0 || h <= 0 || [x, y, w, h].some(n => Math.abs(n) > 16384)) return { failed_pin: pin };
    if (x + w > 0 && y + h > 0 && x < args.width && y < args.height) {
      clips.push(null);
      continue;
    }
    const { rect } = measured;
    const root = document.scrollingElement;
    const left = rect.left + scrollX, top = rect.top + scrollY;
    if (!root || node.getClientRects().length !== 1 || left < 0 || top < 0 ||
        rect.right + scrollX > root.scrollWidth || rect.bottom + scrollY > root.scrollHeight) return { failed_pin: pin };
    // A document clip cannot reveal content clipped inside a nested scroller or a viewport-bound layer.
    for (let el = node; el; el = el.parentElement) {
      const css = el === node ? measured.css : getComputedStyle(el);
      if (css.position === 'fixed' || css.position === 'sticky' || css.clip !== 'auto' || css.clipPath !== 'none' ||
          css.maskImage !== 'none' || /\b(paint|strict|content)\b/.test(css.contain)) return { failed_pin: pin };
      if (el === node || el === root || (css.overflowX === 'visible' && css.overflowY === 'visible')) continue;
      const box = el.getBoundingClientRect();
      const x = box.left + el.clientLeft, y = box.top + el.clientTop;
      if (css.transform !== 'none' || css.rotate !== 'none' || css.scale !== 'none' || css.zoom !== '1' ||
          (css.overflowX !== 'visible' && (rect.left < x || rect.right > x + el.clientWidth)) ||
          (css.overflowY !== 'visible' && (rect.top < y || rect.bottom > y + el.clientHeight))) return { failed_pin: pin };
    }
    clips.push([left, top, rect.width, rect.height]);
  }
  return { url: url.href, viewport: [innerWidth, innerHeight], scroll: [scrollX, scrollY].map(Math.round), marks,
    ...(clips.some(Boolean) && { clips }) };
}

// Only serialized into the private CEF annotation world. The shared DOM host carries no data.
function liveAnnotationOverlay(command, { key, pins, hits, url, pin, id, scroll }, blocked) {
  let state = globalThis.ddgNativeAnnotationOverlay;
  if (command === 'sync' && (self !== top || location.href !== url || document.designMode !== 'off' ||
      document.visibilityState !== 'visible')) return false;
  if (command === 'sync' && state?.key !== key) {
    state?.drop();
    state = undefined;
  }
  if (command === 'off' || command === 'suspend') {
    if (state?.key === key) {
      if (command === 'off') state.drop();
      else state.stop();
    }
    if (command === 'off') return true;
    // Let CEF paint the clean surface before asking the browser process for its pixels.
    if (document.visibilityState !== 'visible') return false;
    return new Promise(resolve => {
      let frame;
      const timer = setTimeout(() => { cancelAnimationFrame(frame); resolve(false); }, 500);
      frame = requestAnimationFrame(() => {
        frame = requestAnimationFrame(() => { clearTimeout(timer); resolve(true); });
      });
    });
  }
  if (command === 'sync' && !state) {
    const host = document.createElement('div');
    host.setAttribute('aria-hidden', 'true');
    host.style.cssText = 'all:initial!important;display:block!important;position:fixed!important;inset:0!important;z-index:2147483647!important;pointer-events:none!important;contain:strict!important';
    const shadow = host.attachShadow({ mode: 'closed' });
    // Page CSS can give generated boxes pointer-events even when the host itself has none.
    const style = new CSSStyleSheet();
    style.replaceSync(':host::before, :host::after { content: none !important; }');
    shadow.adoptedStyleSheets = [style];
    const widgets = Array.from({ length: 9 }, () => {
      const box = document.createElement('div');
      box.style.cssText = 'position:absolute;box-sizing:border-box;border:2px solid #7168ef;background:#7168ef22;pointer-events:none';
      const label = document.createElement('span');
      label.style.cssText = 'position:absolute;left:-2px;padding:2px 5px;border-radius:3px;background:#5046ca;color:white;font:12px/16px system-ui;white-space:nowrap;pointer-events:none';
      box.hidden = true;
      box.append(label);
      return { box, label };
    });
    let frame = 0, timer = 0, expires = 0, listeners;
    const clearHover = () => { state.hover = null; };
    function move(event) {
      if (event.isTrusted && event.pointerType === 'mouse' && event.buttons === 0) {
        state.hover = [event.clientX, event.clientY];
      }
    }
    function exit(event) {
      if (event.isTrusted && event.pointerType === 'mouse' &&
          (!event.relatedTarget || event.relatedTarget.matches?.('iframe,frame,object,embed,portal,fencedframe'))) clearHover();
    }
    function draw() {
      if (location.href !== url || document.designMode !== 'off' || !host.isConnected || performance.now() >= expires) {
        state.drop();
        return;
      }
      // Scrolling/reflow can move a different element under a stationary pointer.
      const pointed = state.hover && document.elementFromPoint(...state.hover);
      widgets.forEach((widget, pin) => {
        const { box, label } = widget;
        const node = pin ? state.marks.get(pin)?.ref.deref() : pointed;
        const eligible = node?.isConnected && node.getRootNode() === document && !node.closest(blocked) &&
          node.namespaceURI === 'http://www.w3.org/1999/xhtml' && /^[a-z_][a-z0-9_-]{0,47}$/i.test(node.localName) &&
          !/(?:password|secret|credential|token|session|private|cookie|bearer)|[a-z0-9]{24}/i.test(node.localName);
        const rect = eligible && node.getBoundingClientRect();
        const css = rect && getComputedStyle(node);
        const shown = !!rect && css.visibility === 'visible' && Number(css.opacity) !== 0 && rect.width > 0 && rect.height > 0 &&
          rect.right > 0 && rect.bottom > 0 && rect.left < innerWidth && rect.top < innerHeight;
        if (box.hidden === shown) box.hidden = !shown;
        if (!shown) return;
        const text = pin ? String(pin) : `${node.localName} ${Math.round(rect.width)} × ${Math.round(rect.height)}`;
        if (widget.text !== text) {
          label.textContent = widget.text = text;
          widget.labelWidth = label.offsetWidth;
        }
        const position = [rect.left, rect.top, rect.width, rect.height, innerWidth];
        if (!widget.position || position.some((value, i) => value !== widget.position[i]) || widget.width !== widget.labelWidth) {
          widget.position = position;
          widget.width = widget.labelWidth;
          Object.assign(box.style, { left: `${rect.left}px`, top: `${rect.top}px`, width: `${rect.width}px`, height: `${rect.height}px` });
          label.style.top = pin ? '-2px' : rect.top >= 22 ? '-22px' : '18px';
          label.style.left = `${Math.max(0, Math.min(rect.left, innerWidth - widget.labelWidth)) - rect.left - 2}px`;
        }
      });
      frame = requestAnimationFrame(draw);
    }
    state = globalThis.ddgNativeAnnotationOverlay = {
      key, marks: new Map(), hover: null,
      show() {
        if (listeners) return;
        listeners = new AbortController();
        const listen = { signal: listeners.signal, capture: true, passive: true };
        // The shield delivers only mouse movement; never listen for activation or send data to Native.
        addEventListener('pointermove', move, listen);
        addEventListener('pointerout', exit, listen);
        addEventListener('blur', event => { if (event.isTrusted) clearHover(); }, { ...listen, capture: false });
        addEventListener('pagehide', event => { if (event.isTrusted) this.drop(); }, listen);
        document.addEventListener('visibilitychange', () => {
          if (document.visibilityState !== 'visible') clearHover();
        }, listen);
        shadow.replaceChildren(...widgets.map(({ box }) => box));
        document.documentElement.append(host);
        this.renew();
        draw();
      },
      renew() {
        if (!host.isConnected) return;
        // Expire stale visuals when the private worker can no longer send cleanup.
        clearTimeout(timer);
        expires = performance.now() + 10_000;
        timer = setTimeout(() => this.drop(), 10_000);
      },
      stop() {
        listeners?.abort();
        listeners = undefined;
        clearTimeout(timer);
        cancelAnimationFrame(frame);
        shadow.replaceChildren();
        host.remove();
        this.hover = null;
      },
      drop() {
        this.stop();
        if (globalThis.ddgNativeAnnotationKey === key) {
          globalThis.ddgNativeAnnotations.clear();
          globalThis.ddgNativeAnnotationCandidates?.clear();
        }
        globalThis.ddgNativeAnnotationOverlay = undefined;
      },
    };
  }
  if (state?.key !== key) return false;
  if (command === 'sync') {
    const sameKey = globalThis.ddgNativeAnnotationKey === key;
    const accepted = sameKey && globalThis.ddgNativeAnnotations;
    const pending = sameKey && globalThis.ddgNativeAnnotationCandidates;
    state.marks = new Map(pins.flatMap((pin, index) => {
      const candidate = pending && pending.get(pin);
      if (candidate?.accepted && candidate.id === hits[index]) {
        pending.delete(pin);
        return [[pin, candidate]];
      }
      const entry = accepted && accepted.get(pin);
      return entry?.id === hits[index] ? [[pin, entry]] : [];
    }));
    globalThis.ddgNativeAnnotationKey = key;
    globalThis.ddgNativeAnnotations = state.marks;
    globalThis.ddgNativeAnnotationCandidates = pending || new Map();
    state.show();
  } else if (command === 'accept') {
    const candidate = globalThis.ddgNativeAnnotationCandidates?.get(pin);
    if (candidate?.id !== id || scroll[0] !== Math.round(scrollX) || scroll[1] !== Math.round(scrollY)) return false;
    candidate.accepted = true;
  } else if (command === 'renew') {
    state.renew();
  }
  return true;
}

const frameStamp = frame => JSON.stringify([frame.id, frame.loaderId, frame.url, frame.urlFragment]);
const sameCefGeometry = (a, b) => a && b && a.width === b.width && a.height === b.height &&
  a.cssWidth === b.cssWidth && a.cssHeight === b.cssHeight && a.zoom === b.zoom && a.dpr === b.dpr;
const sameCefView = (a, b) => sameCefGeometry(a, b) && a.pageX === b.pageX && a.pageY === b.pageY;

async function cefGeometry(cdp, frameId, width, height) {
  const { cssVisualViewport: { pageX, pageY, scale, zoom } } = await cdp('Page.getLayoutMetrics');
  if (scale !== 1 || !Number.isFinite(zoom) || zoom <= 0 || !Number.isFinite(pageX) || !Number.isFinite(pageY)) return;
  const { executionContextId } = await cdp('Page.createIsolatedWorld', { frameId, worldName: 'ddg-native-annotation' });
  const { result, exceptionDetails } = await cdp('Runtime.evaluate', {
    contextId: executionContextId, expression: '({cssWidth:innerWidth,cssHeight:innerHeight,dpr:devicePixelRatio,title:document.title.slice(0,192)})',
    returnByValue: true, timeout: 750,
  });
  if (exceptionDetails || !result?.value) return;
  const { cssWidth, cssHeight, dpr, title } = result.value;
  // innerWidth/Height include scrollbars and are rounded in CSS pixels.
  if (!integer(cssWidth, 1, 16384) || !integer(cssHeight, 1, 16384) || !Number.isFinite(dpr) || dpr <= 0 ||
      Math.abs(cssWidth - width / zoom) > 0.51 || Math.abs(cssHeight - height / zoom) > 0.51) return;
  return { width, height, cssWidth, cssHeight, dpr, zoom, pageX, pageY, title: typeof title === 'string' ? title : '' };
}

function cefClip({ width, height, pageX, pageY, zoom, dpr }, scale = 1) {
  // CDP's clip is in DIPs; its encoder otherwise returns backing pixels on Retina.
  return { x: pageX * zoom, y: pageY * zoom, width, height, scale: scale * zoom / dpr };
}

function jpegDimensions(data) {
  // Chromium's baseline JPEG has a small fixed header before the first scan.
  const raw = Buffer.from(data.slice(0, 4096), 'base64');
  if (raw[0] !== 0xff || raw[1] !== 0xd8) return [];
  for (let i = 2; i + 8 < raw.length && raw[i] === 0xff;) {
    const marker = raw[i + 1], length = raw.readUInt16BE(i + 2);
    if (marker === 0xc0 && length >= 8) return [raw.readUInt16BE(i + 7), raw.readUInt16BE(i + 5)];
    if (length < 2 || marker === 0xda) break;
    i += 2 + length;
  }
  return [];
}

function pngDimensions(data) {
  if (typeof data !== 'string' || data.length > MAX_JPEG) return [];
  const raw = Buffer.from(data.slice(0, 32), 'base64');
  return raw.length === 24 && raw.subarray(0, 16).equals(Buffer.from('89504e470d0a1a0a0000000d49484452', 'hex'))
    ? [raw.readUInt32BE(16), raw.readUInt32BE(20)] : [];
}

const pngMatches = (data, width, height) => fitsRaster(width, height, ...pngDimensions(data));

function cefJpegMatches(data, width, height, scale) {
  if (typeof data !== 'string' || data.length > MAX_JPEG) return false;
  const [w, h] = jpegDimensions(data);
  return fitsRaster(width, height, w, h) &&
    (scale === 1 ? w === width && h === height : Math.abs(w - width * scale) <= 2 && Math.abs(h - height * scale) <= 2);
}

export function createEmbeddedView(output, { pooled = false, local = false, onOverflow, host = false, cef = false } = {}) {
  let initialAvailable = local || host;
  const ready = Promise.withResolvers();
  // Only targets created by this browser UI are registered.
  const tabs = new Map();
  const annotationsAvailable = tab => (local || host) && tab?.pageEvents;
  let chrome, send, active, displayed, pointerGrant;
  let selection = 0;
  let annotationRevision = 1;
  let annotationBusy = false;
  let offEvents, projectionAbort, cefPreview, cefOverlay, cefLeaseTimer, cefReview, remoteReview;
  let subscription, cast, latest, lastSample, streamTimer, streamRunning, streamWriting, streamDirty;
  let retryTimer, bindFailures = 0;
  let nextFrameAt = 0;
  function invalidateView() {
    cefReview = undefined;
    if (cefOverlay) run(clearCefOverlay).catch(() => {});
    if (pooled) {
      displayed = undefined;
      framePending = undefined;
      invalidateStream();
      if (!host) notify({ viewInvalidated: true });
    }
  }
  function notify(record) {
    if (!closed && chrome?.connected !== false) output.write(JSON.stringify(record) + '\n', error => { if (error) close(); });
  }
  const notifyPointer = pointer => notify({ pointer });
  function invalidatePointer(notify = true) {
    if (!pointerGrant) return;
    const { grant, observation } = pointerGrant;
    pointerGrant = undefined;
    projectionAbort?.abort();
    if (observation && cef) {
      for (const method of ['Network.disable', 'Runtime.disable']) void send(method, {}, CEF_SESSION).catch(() => {});
    } else if (observation) void send('Target.detachFromTarget', { sessionId: observation }).catch(() => {});
    if (notify) notifyPointer({ grant });
  }
  function current(authority) {
    return !closed && chrome.connected !== false && !output.destroyed && output.writableEnded !== true &&
      pointerGrant === authority && active === authority.target && tabs.get(active)?.epoch === authority.epoch;
  }
  async function live(authority, revision) {
    if (!current(authority)) return false;
    const { target, origin } = authority;
    const { targetInfo } = cef ? {} : await send('Target.getTargetInfo', { targetId: target });
    const stamp = cef ? await documentStamp(await session(target, true)) : undefined;
    if (!current(authority)) return false;
    if (cef ? stamp !== authority.stamp : targetInfo?.targetId !== target || targetInfo.type !== 'page' ||
        httpOrigin(targetInfo.url) !== origin || (local && httpUrl(targetInfo.url, true) !== authority.url)) {
      invalidatePointer();
      return false;
    }
    return revision === undefined || tabs.get(target).revision === revision;
  }
  function observeOrigin(tab, origin) {
    if (tab.origin === origin) return;
    tab.origin = origin;
    tab.epoch++;
    if (pointerGrant && tabs.get(pointerGrant.target) === tab) invalidatePointer();
  }
  let closed = false;
  let framePending;
  let queued = 0;
  let pendingMotion;
  let serial = ready.promise;
  function run(work) {
    pendingMotion = undefined;
    if (pooled && queued >= MAX_CONTROL_QUEUE) {
      onOverflow?.();
      return Promise.resolve();
    }
    queued++;
    const task = serial.then(() => { if (!closed) return work(); }).finally(() => { queued--; });
    serial = task.catch(() => {});
    return task;
  }
  function queueMotion(view, seen, authority) {
    const previous = pendingMotion;
    pendingMotion = undefined;
    const { op, target, x, y, dx, dy } = view;
    if (target !== active || seen?.target !== target || !inside(seen, x, y) ||
        (op === 'wheel' && (!Number.isFinite(dx) || !Number.isFinite(dy)))) return;
    const revision = tabs.get(target)?.revision;
    if (previous && previous.seen === seen && previous.authority === authority && previous.revision === revision &&
        previous.view.target === target && previous.view.op === op) {
      if (op === 'move') {
        previous.view = view;
        pendingMotion = previous;
        return;
      }
      const sumX = previous.view.dx + dx, sumY = previous.view.dy + dy;
      // Reversed deltas don't cancel at a scroll boundary.
      if (previous.view.x === x && previous.view.y === y && Number.isFinite(sumX) && Number.isFinite(sumY) &&
          compatibleDelta(previous.view.dx, dx) && compatibleDelta(previous.view.dy, dy)) {
        previous.view = { ...view, dx: sumX, dy: sumY };
        pendingMotion = previous;
        return;
      }
    }
    // Leave room for discrete input and stream work even when motion cannot be merged.
    if (queued >= MAX_CONTROL_QUEUE - 16) return;
    const motion = { view, seen, authority, revision };
    run(() => {
      if (pendingMotion === motion) pendingMotion = undefined;
      if (revision === tabs.get(target)?.revision) return operate(motion.view, seen);
    }).catch(() => {});
    pendingMotion = motion;
  }
  function close() {
    if (closed) return;
    closed = true;
    clearTimeout(streamTimer);
    clearTimeout(retryTimer);
    clearInterval(cefLeaseTimer);
    subscription = latest = lastSample = undefined;
    if (cast) void stopCast().catch(() => {});
    offEvents?.();
    invalidatePointer(false);
    ready.resolve();
    output.off('close', close);
  }
  output.on('error', close);
  output.once('close', close);

  function register(target) {
    if (!targetId(target) || tabs.size >= MAX_TABS) throw new Error('Embedded tab limit');
    tabs.set(target, { epoch: 0, revision: 0, document: 0, ...(host && { alias: randomUUID() }) });
  }
  function forget(target) {
    if (pointerGrant?.target === target) invalidatePointer();
    tabs.delete(target);
    if (displayed?.target === target) displayed = undefined;
    if (active === target) {
      active = undefined;
      invalidateView();
    }
  }
  async function activate(target) {
    if (!tabs.has(target) || target === active) return;
    invalidatePointer();
    const previous = tabs.get(active);
    if (previous) {
      previous.epoch++;
      if (host) previous.alias = randomUUID();
    }
    if (host) tabs.get(target).alias = randomUUID();
    displayed = undefined;
    selection++;
    annotationRevision++;
    await send('Target.activateTarget', { targetId: target });
    if (tabs.has(target)) {
      active = target;
      invalidateView();
    }
  }
  async function documentStamp(cdp) {
    const { frameTree: { frame } } = await cdp('Page.getFrameTree');
    return frameStamp(frame);
  }

  async function viewport(cdp, tab, width, height) {
    if (tab.width === width && tab.height === height) return;
    await cdp('Emulation.setDeviceMetricsOverride', { width, height, deviceScaleFactor: 1, mobile: false });
    tab.width = width;
    tab.height = height;
    tab.layout = (tab.layout ?? 0) + 1;
  }

  function viewRecord(target, pages, info, width, height, jpeg, captureId) {
    // Chrome versions disagree on whether the default blank page has a title.
    const pageTitle = info => title(info.title || (info.url === 'about:blank' ? 'about:blank' : ''));
    return { target: host ? tabs.get(target).alias : target, url: httpUrl(info.url, true),
      title: pageTitle(info), width, height, jpeg, captureId,
      tabs: pages.filter(info => tabs.has(info.targetId)).map(info => ({
        target: host ? tabs.get(info.targetId).alias : info.targetId, title: pageTitle(info),
      })) };
  }

  function invalidateStream() {
    if (!subscription && !cast) return;
    if (cast) cast.valid = false;
    latest = lastSample = remoteReview = undefined;
    streamDirty = true;
    bindFailures = 0;
    clearTimeout(retryTimer);
    retryTimer = undefined;
    clearTimeout(streamTimer);
    streamTimer = undefined;
    scheduleStream();
  }

  async function streamCommand(view) {
    if (view.op === 'stream' && (!validViewport(view) || !integer(view.captureId, 1, Number.MAX_SAFE_INTEGER))) {
      return notApplied();
    }
    subscription = view.op === 'stream' ? view : undefined;
    invalidateStream();
    if (host) {
      streamDirty = false;
      try {
        await bindStream();
        // A commit can supersede setup while Chrome is acknowledging the start.
        if (subscription && !cast?.valid) await bindStream();
        if (subscription && !cast?.valid) notApplied();
      } catch (error) {
        subscription = undefined;
        invalidateStream();
        throw error;
      }
    }
  }

  function scheduleStream() {
    if (closed || streamTimer || streamRunning || (!streamDirty && (!latest || streamWriting))) return;
    streamTimer = setTimeout(() => {
      streamTimer = undefined;
      streamRunning = true;
      run(async () => {
        if (streamDirty) {
          streamDirty = false;
          const wanted = subscription;
          try { await bindStream(); }
          catch {
            if (!closed && chrome.connected !== false && wanted === subscription && !streamDirty) {
              if (wanted && ++bindFailures <= 2) {
                retryTimer = setTimeout(() => {
                  retryTimer = undefined;
                  if (closed || subscription !== wanted) return;
                  streamDirty = true;
                  scheduleStream();
                }, 75 * bindFailures);
              } else captureFailed();
            }
          }
        }
        if (latest && !streamWriting && performance.now() >= nextFrameAt) await emitStream();
      }).catch(() => {
        if (!closed && !host && chrome?.connected !== false) captureFailed();
      }).finally(() => {
        streamRunning = false;
        scheduleStream();
      });
    }, streamDirty ? 0 : Math.max(0, Math.ceil(nextFrameAt - performance.now())));
  }

  async function stopCast() {
    const old = cast;
    old.valid = false;
    // Detaching ends the screencast and makes its queued events unambiguously stale.
    await (old.stopping ??= send('Target.detachFromTarget', { sessionId: old.sessionId }).catch(error => {
      if (cast === old && tabs.has(old.target) && chrome.connected !== false) {
        old.stopping = undefined;
        throw error;
      }
    }));
    if (cast === old) cast = undefined;
  }

  async function bindStream() {
    if (cast && !cast.valid) await stopCast();
    const wanted = subscription;
    if (!wanted || closed || cast) return;
    if (!active && tabs.size) await activate(tabs.keys().next().value);
    const target = active;
    if (!target || closed || subscription !== wanted) return;
    const tab = tabs.get(target);
    const cdp = await session(target, true);
    const { width, height } = wanted;
    await viewport(cdp, tab, width, height);
    if (closed || subscription !== wanted || active !== target) return;
    const { sessionId } = await send('Target.attachToTarget', { targetId: target, flatten: true });
    const binding = cast = { valid: true, wanted, target, sessionId };
    let started = false;
    try {
      binding.stamp = await documentStamp((method, params) => send(method, params, sessionId));
      tab.frame ??= JSON.parse(binding.stamp)[0];
      if (closed || subscription !== wanted || active !== target || !binding.valid || cast !== binding) return;
      const { maxWidth, maxHeight } = rasterLimit(width, height);
      await send('Page.startScreencast', { format: 'jpeg', quality: maxWidth * maxHeight > 1_600_000 ? 60 : 70,
        maxWidth, maxHeight }, sessionId);
      started = cast === binding;
    } finally {
      if (!started && cast === binding) {
        latest = lastSample = undefined;
        await stopCast();
      }
    }
  }

  function onScreencast({ sessionId: frameId, data, metadata }, sessionId) {
    if (!cast || sessionId !== cast.sessionId) return;
    // Ack even dropped frames: Chrome stalls when its few in-flight slots stay occupied.
    void send('Page.screencastFrameAck', { sessionId: frameId }, sessionId).catch(() => {});
    const { width, height } = cast.wanted;
    if (!cast.valid || typeof data !== 'string' || !data || data.length > MAX_JPEG ||
        metadata?.deviceWidth !== width || metadata?.deviceHeight !== height) return;
    // The compositor can pair a transition surface with the new viewport metadata.
    const [w, h] = jpegDimensions(data);
    const { maxWidth, maxHeight } = rasterLimit(width, height);
    if (!fitsRaster(width, height, w, h) || w > maxWidth + 2 || h > maxHeight + 2) return;
    latest = { binding: cast, jpeg: data, revision: annotationRevision };
    scheduleStream();
  }

  function refreshStream() {
    latest ??= lastSample;
    scheduleStream();
  }

  async function emitStream() {
    const { binding } = latest;
    const { target, sessionId, wanted: { width, height, captureId } } = binding;
    const tab = tabs.get(target);
    const current = () => !closed && chrome.connected !== false && binding.valid && active === target &&
      latest?.binding === binding;
    try {
      const { targetInfos } = await send('Target.getTargets');
      if (!current()) return;
      const pages = targetInfos.filter(info => info.type === 'page' && tabs.has(info.targetId));
      const info = pages.find(info => info.targetId === target);
      if (!info) return;
      const stamp = await documentStamp((method, params) => send(method, params, sessionId));
      if (!current() || stamp !== binding.stamp || JSON.parse(stamp).slice(2).join('') !== info.url) return;
      const { jpeg, revision } = lastSample = latest;
      const origin = httpOrigin(info.url);
      if (!tab.observedCommit) observeOrigin(tab, origin);
      const view = viewRecord(target, pages, info, width, height, jpeg, captureId);
      if (annotationsAvailable(tab) && origin && revision === annotationRevision) view.annotation_revision = revision;
      if (!host && tab.pointerEvents && !tab.loading && origin && tab.origin === origin) view.pointer_epoch = tab.epoch;
      displayed = { target, width, height, selection, stamp, binding, captureId, layout: tab.layout,
        annotationRevision: revision, ...(host ? { alias: view.target } : { origin, url: view.url, epoch: view.pointer_epoch }) };
      streamWriting = true;
      nextFrameAt = performance.now() + STREAM_INTERVAL_MS;
      output.write(JSON.stringify(host ? { stream: view } : { view }) + '\n', error => {
        streamWriting = false;
        if (error) close();
        else scheduleStream();
      });
    } finally {
      if (latest?.binding === binding) latest = undefined;
    }
  }

  async function captureCef(width, height, probe, request) {
    cefReview = undefined;
    const live = request.live === true;
    if (live && pointerGrant) return;
    const target = active;
    const tab = tabs.get(target);
    const cdp = await session(target, true);
    const { revision } = tab;
    const { frameTree: { frame } } = await cdp('Page.getFrameTree');
    const stamp = frameStamp(frame);
    const origin = httpOrigin(frame.url);
    const current = () => !closed && framePending === request && revision === tab.revision;
    if (!current()) return;
    tab.frame = frame.id;
    observeOrigin(tab, origin);
    if (displayed?.stamp && displayed.stamp !== stamp && displayed.epoch === tab.epoch) tab.epoch++;
    if (pointerGrant && pointerGrant.stamp !== stamp) invalidatePointer();
    const geometry = await cefGeometry(cdp, frame.id, width, height);
    if (!current()) return;
    if (!(live ? sameCefGeometry : sameCefView)(geometry, displayed?.geometry) || stamp !== displayed.stamp ||
        (!probe && live !== displayed.live)) annotationRevision++;
    if ((!geometry && !probe) || (live && (!annotationsAvailable(tab) || !origin))) return;
    const captureRevision = annotationRevision;
    let jpeg = '';
    if (!probe && !live) {
      if (cefOverlay && (!await evaluateCefOverlay(cefOverlay, 'suspend') || !current() ||
          stamp !== await documentStamp(cdp) || !current())) return;
      const { maxWidth, maxHeight, scale } = rasterLimit(width, height);
      jpeg = (await cdp('Page.captureScreenshot', { format: 'jpeg',
        quality: maxWidth * maxHeight > 1_600_000 ? 60 : 70, fromSurface: true,
        captureBeyondViewport: true, clip: cefClip(geometry, scale) })).data;
      const after = await cefGeometry(cdp, frame.id, width, height);
      if (!sameCefView(geometry, after) || !cefJpegMatches(jpeg, width, height, scale)) return;
    }
    if (stamp !== await documentStamp(cdp) || !current() || (live && pointerGrant)) return;
    const info = { targetId: target, url: frame.url + (frame.urlFragment ?? ''), title: geometry?.title };
    const view = viewRecord(target, [info], info, width, height, jpeg, request.captureId);
    if (tab.pointerEvents && origin && geometry) view.pointer_epoch = tab.epoch;
    if (!probe && annotationsAvailable(tab) && origin) view.annotation_revision = captureRevision;
    displayed = { target, selection, origin, width, height, geometry, stamp, epoch: view.pointer_epoch,
      captureId: request.captureId, annotationRevision: captureRevision, live };
    if (view.annotation_revision && !live) cefPreview = displayed;
    framePending = undefined;
    notify({ view });
    return true;
  }

  async function capture(width, height, probe, request) {
    if (framePending !== request) return;
    if (cef) return captureCef(width, height, probe, request);
    const document = tabs.get(active)?.document;
    const captureRevision = annotationRevision;
    const { targetInfos } = await send('Target.getTargets');
    const pages = targetInfos.filter(info => info.type === 'page' && tabs.has(info.targetId));
    const live = new Set(pages.map(info => info.targetId));
    for (const target of tabs.keys()) if (!live.has(target)) forget(target);
    if (!active && pages.length) await activate(pages[0].targetId);
    const target = active;
    const info = pages.find(info => info.targetId === target);
    if (!info) return;
    const url = httpUrl(info.url, true);
    const origin = httpOrigin(url);
    const cdp = await session(target, probe && !!origin);
    const tab = tabs.get(target);
    if (!tab.observedCommit) observeOrigin(tab, origin);
    if (probe && origin && tab.origin !== origin) return;
    const epoch = tab.epoch;
    const alias = tab.alias;
    const stamp = host || local ? await documentStamp(cdp) : undefined;
    if (host && probe) {
      // A Host Agent's probe supplies a default size, not a resize request.
      if (tab.width !== undefined) {
        ({ width, height } = tab);
      } else {
        const { executionContextId: contextId } = await cdp('Page.createIsolatedWorld', {
          frameId: JSON.parse(stamp)[0], worldName: 'ddg-host-viewport',
        });
        const { result, exceptionDetails } = await cdp('Runtime.evaluate', {
          expression: '({width:innerWidth,height:innerHeight})', contextId, returnByValue: true, timeout: 750,
        });
        if (exceptionDetails || !result.value || !validViewport(result.value)) return;
        ({ width, height } = result.value);
      }
    } else {
      if (cast?.valid && (cast.wanted.width !== width || cast.wanted.height !== height)) invalidateStream();
      await viewport(cdp, tab, width, height);
    }
    let jpeg = '';
    if (!probe) {
      // An explicit viewport clip captures even while a navigation swaps renderers.
      const { cssVisualViewport: { pageX: x, pageY: y } } = await cdp('Page.getLayoutMetrics');
      if (framePending !== request) return;
      const { maxWidth, maxHeight, scale } = rasterLimit(width, height);
      const quality = maxWidth * maxHeight > 1_600_000 ? 60 : 70;
      ({ data: jpeg } = await cdp('Page.captureScreenshot', { format: 'jpeg', quality,
        fromSurface: true, captureBeyondViewport: true, clip: { x, y, width, height, scale } }));
    }
    if (stamp !== undefined && stamp !== await documentStamp(cdp)) return;
    if (closed || framePending !== request || active !== target || (host && alias !== tab.alias)) return;
    if (!probe && (!jpeg || jpeg.length > MAX_JPEG)) {
      if (!host) captureFailed();
      return;
    }
    const hostUrl = host ? JSON.parse(stamp).slice(2).join('') : undefined;
    if (host && hostUrl !== info.url) return;
    const view = viewRecord(target, pages, info, width, height, jpeg, request.captureId);
    if (host) {
      // Metadata reads and explicit captures must not replace a selected stream's annotation scope.
      if (cast?.valid && cast.target === target && cast.stamp === stamp && displayed?.binding === cast) {
        return view;
      }
      displayed = { target, width, height, selection, alias, stamp };
      return view;
    }
    if (annotationsAvailable(tab) && !probe && origin && captureRevision === annotationRevision) {
      view.annotation_revision = captureRevision;
    }
    if (tab.pointerEvents && !tab.loading && origin && tab.origin === origin && tab.epoch === epoch && tab.document === document) view.pointer_epoch = epoch;
    // A caller can request its next frame as soon as it reads this one, before the write callback.
    framePending = undefined;
    await new Promise(resolve => {
      output.write(JSON.stringify({ view }) + '\n', error => {
        if (error) close();
        resolve();
      });
      displayed = { target, width, height, selection, origin, url: view.url, epoch: view.pointer_epoch,
        captureId: request.captureId, stamp, layout: tab.layout, annotationRevision: captureRevision };
    });
    return true;
  }

  async function session(target, requireEvents = false) {
    const tab = tabs.get(target);
    if (!tab.sessionId) {
      tab.sessionId = cef ? CEF_SESSION : (await send('Target.attachToTarget', { targetId: target, flatten: true })).sessionId;
      if (pooled && !cef) await send('Emulation.setFocusEmulationEnabled', { enabled: true }, tab.sessionId);
    }
    if (!tab.pageEvents) {
      const sessionId = tab.sessionId;
      tab.pageEvents = await send('Page.enable', {}, sessionId).then(() => tab.sessionId === sessionId, () => false);
      tab.pointerEvents = tab.pageEvents;
      if (!tab.pageEvents && (requireEvents || host)) {
        resetSession(tab);
        if (!cef) await send('Target.detachFromTarget', { sessionId }).catch(() => {});
        throw new Error('Navigation events unavailable for probe');
      }
      if (tab.pointerEvents) {
        // No runImmediately: an already loaded document could have unobserved edits.
        await send('Page.addScriptToEvaluateOnNewDocument', {
          source: `(${watchEdits})(${JSON.stringify(privateNodes)})`, worldName: INSPECTION_WORLD,
        }, sessionId).catch(() => {});
      }
    }
    return (method, params) => send(method, params, tab.sessionId);
  }

  function resetSession(tab) {
    tab.sessionId = tab.width = tab.height = tab.loading = undefined;
    tab.pointerEvents = tab.pageEvents = false;
    if (host) tab.alias = randomUUID();
    tab.epoch++;
  }

  async function isolated(cdp, authority, revision, kind, selector, point, tree) {
    const { frame } = tree ?? (await cdp('Page.getFrameTree')).frameTree;
    if (!current(authority) || tabs.get(active).revision !== revision || httpOrigin(frame.url) !== authority.origin ||
        (cef && frameStamp(frame) !== authority.stamp)) return null;
    return inspectFrame(cdp, frame, authority.origin, kind, selector, point,
      () => current(authority) && tabs.get(active).revision === revision);
  }

  async function inspectFrame(cdp, frame, origin, kind, selector, point, current, requireWatch = false) {
    const { executionContextId } = await cdp('Page.createIsolatedWorld', { frameId: frame.id, worldName: INSPECTION_WORLD });
    if (!current()) return null;
    const args = [origin, kind, selector ?? null, point ?? null, privateNodes, requireWatch].map(value => JSON.stringify(value)).join(',');
    const { result, exceptionDetails } = await cdp('Runtime.evaluate', {
      expression: `(${inspectPage})(${args})`,
      contextId: executionContextId, returnByValue: true, timeout: 750,
    });
    return !current() || exceptionDetails ? null : result.value;
  }

  function inspectionData(kind, data) {
    if (kind === 'css') return { data };
    return { data: data.elements.map(({ tag, id, bounds, text }) => ({ tag, bounds,
      ...(id && safeText(id) === id ? { selector: `${tag}#${id}` } : {}),
      html: `<${tag}>${text.map(([value]) => escapeHtml(safeText(value))).join(' ')}</${tag}>` })) };
  }

  async function inputAllowed(cdp, authority, revision, point) {
    const { frameTree } = await cdp('Page.getFrameTree');
    // shortcut: decline agent input when subframes exist, until input can be pinned atomically to a frame.
    return !frameTree.childFrames?.length && await isolated(cdp, authority, revision, 'input', null, point, frameTree) === true &&
      current(authority) && tabs.get(active).revision === revision;
  }

  async function observeEvents(authority) {
    if (!await live(authority)) return;
    const sessionId = cef ? CEF_SESSION : (await send('Target.attachToTarget', { targetId: authority.target, flatten: true })).sessionId;
    if (!current(authority)) {
      if (!cef) await send('Target.detachFromTarget', { sessionId });
      return;
    }
    authority.observation = sessionId;
    const { frameTree: { frame } } = await send('Page.getFrameTree', {}, sessionId);
    if (!current(authority) || httpOrigin(frame.url) !== authority.origin || (cef && frameStamp(frame) !== authority.stamp)) return;
    authority.frame = tabs.get(authority.target).frame = frame.id;
    authority.loader = frame.loaderId;
    authority.since = Date.now();
    await send('Runtime.enable', {}, sessionId);
    if (!current(authority)) return;
    await send('Network.enable', {}, sessionId);
    if (current(authority)) authority.eventsReady = true;
  }

  function collect(authority, method, params = {}) {
    const record = (buffer, value) => {
      if (buffer.length === MAX_EVENTS) buffer.shift();
      buffer.push(value);
    };
    if (method === 'Runtime.executionContextsCleared') authority.context = undefined;
    if (method === 'Runtime.executionContextDestroyed' && params.executionContextId === authority.context) authority.context = undefined;
    if (method === 'Runtime.executionContextCreated' && params.context.auxData?.isDefault &&
        params.context.auxData.frameId === authority.frame) authority.context = params.context.id;
    const source = location => ({
      ...(integer(location?.lineNumber, 0, 1_000_000) ? { line: location.lineNumber + 1 } : {}),
      ...(integer(location?.columnNumber, 0, 1_000_000) ? { column: location.columnNumber + 1 } : {}),
    });
    if (method === 'Runtime.consoleAPICalled' && authority.context !== undefined &&
        params.executionContextId === authority.context && params.timestamp > authority.since) {
      const level = ['debug', 'log', 'info', 'warning', 'error', 'assert', 'trace'].includes(params.type) ? params.type : 'log';
      const args = params.args.slice(0, 8).map(arg => argumentTypes.has(arg.type) ? arg.type : 'other');
      record(authority.console, { level, args, elapsedMs: Math.round(params.timestamp - authority.since),
        ...source(params.stackTrace?.callFrames[0]) });
    }
    if (method === 'Runtime.exceptionThrown' && authority.context !== undefined &&
        params.exceptionDetails.executionContextId === authority.context && params.timestamp > authority.since) {
      const details = params.exceptionDetails;
      const category = errorTypes.has(details.exception?.className) ? details.exception.className : 'Uncaught exception';
      record(authority.console, { level: 'error', category, elapsedMs: Math.round(params.timestamp - authority.since), ...source(details) });
    }
    if (!method.startsWith('Network.')) return;
    const requests = authority.requests;
    const tracked = requests.get(params.requestId);
    const type = resourceTypes.has(params.type) ? params.type : 'Other';
    const elapsedMs = tracked ? Math.max(0, Math.round((params.timestamp - tracked.start) * 1000)) : 0;
    const response = reply => {
      if (tracked && integer(reply?.status, 100, 599)) record(authority.network,
        { id: tracked.id, event: 'response', status: reply.status, type, elapsedMs });
    };
    if (method === 'Network.requestWillBeSent' && params.frameId === authority.frame && params.loaderId === authority.loader &&
        params.wallTime * 1000 > authority.since) {
      response(params.redirectResponse);
      requests.delete(params.requestId);
      const destination = httpOrigin(params.request.url);
      if (!destination) return;
      const origin = destination === authority.origin ? destination : 'cross-origin';
      const verb = params.request.method;
      const id = ++authority.networkSequence;
      if (requests.size === MAX_EVENTS) requests.delete(requests.keys().next().value);
      requests.set(params.requestId, { id, start: params.timestamp });
      record(authority.network, { id, event: 'request', origin, type,
        method: ['GET', 'POST', 'PUT', 'PATCH', 'DELETE', 'HEAD', 'OPTIONS'].includes(verb) ? verb : 'other' });
    }
    if (method === 'Network.responseReceived' && params.frameId === authority.frame && params.loaderId === authority.loader) response(params.response);
    if (tracked && method === 'Network.loadingFailed') {
      const category = params.canceled ? 'canceled' : params.corsErrorStatus ? 'cors' : params.blockedReason ? 'blocked' : 'network';
      record(authority.network, { id: tracked.id, event: 'failed', category, type, elapsedMs });
    }
    if (method === 'Network.loadingFailed' || method === 'Network.loadingFinished') requests.delete(params.requestId);
  }

  async function screenshot(snapshot, authority, revision) {
    const { width, height } = snapshot;
    if (!integer(width, 1, 8192) || !integer(height, 1, 8192) || width * height > 16_777_216) return inspectionFailed;
    const check = () => current(authority) && tabs.get(active).revision === revision;
    if (!check()) return inspectionFailed;
    if (!cef) return projectScreenshot(send, snapshot, check);
    // CEF pixels stay on the Native review pipe. Only the inert projection reaches agents.
    const abort = projectionAbort = new AbortController();
    let renderer;
    try {
      const { launchChrome } = await import('./runtime.mjs');
      renderer = await launchChrome({ pooled: true, signal: abort.signal });
      return await projectScreenshot(renderer.send, snapshot, check);
    } finally {
      projectionAbort = undefined;
      await renderer?.close();
    }
  }

  async function projectScreenshot(send, { width, height, elements }, check) {
    if (!check() || !integer(width, 1, 8192) || !integer(height, 1, 8192) || width * height > 16_777_216) return inspectionFailed;
    // Render only the synchronous safe projection in a fresh inert target, never capture original pixels.
    const html = elements.map(({ bounds: [x, y, w, h], backgroundColor, color, fontSize, fontWeight, text }) => {
      const box = ([l, t, width, height]) => `position:absolute;left:${l}px;top:${t}px;width:${width}px;height:${height}px;overflow:hidden`;
      return (backgroundColor ? `<div style="${box([x, y, w, h])};background:${backgroundColor}"></div>` : '') +
        text.map(([value, rect]) => `<div style="${box(rect)};white-space:pre-wrap;color:${color ?? 'black'};font:${fontWeight || 400} ${fontSize || 16}px sans-serif">${escapeHtml(safeText(value))}</div>`).join('');
    }).join('');
    const { browserContextId } = await send('Target.createBrowserContext');
    try {
      if (!check()) return inspectionFailed;
      const { targetId } = await send('Target.createTarget', { url: 'about:blank', browserContextId, background: true });
      if (!check()) return inspectionFailed;
      const { sessionId } = await send('Target.attachToTarget', { targetId, flatten: true });
      if (!check()) return inspectionFailed;
      const cdp = (method, params) => send(method, params, sessionId);
      const { frameTree } = await cdp('Page.getFrameTree');
      if (!check()) return inspectionFailed;
      await cdp('Emulation.setDeviceMetricsOverride', { width, height, deviceScaleFactor: 1, mobile: false });
      if (!check()) return inspectionFailed;
      await cdp('Page.setDocumentContent', { frameId: frameTree.frame.id, html: `<!doctype html>
        <meta http-equiv="Content-Security-Policy" content="default-src 'none'; style-src 'unsafe-inline'">
        <body style="margin:0;overflow:hidden">${html}</body>` });
      if (!check()) return inspectionFailed;
      const { scale } = rasterLimit(width, height);
      const { data: jpeg } = await cdp('Page.captureScreenshot', { format: 'jpeg', quality: 70, fromSurface: true,
        captureBeyondViewport: true, clip: { x: 0, y: 0, width, height, scale } });
      return check() && jpeg ? { jpeg, width: Math.max(1, Math.round(width * scale)),
        height: Math.max(1, Math.round(height * scale)) } : inspectionFailed;
    } finally {
      await send('Target.disposeBrowserContext', { browserContextId });
    }
  }

  async function operateAgent(request, authority, revision, receivedAt) {
    const { kind } = request;
    const cdp = await session(authority.target);
    if (!current(authority) || tabs.get(active).revision !== revision) return inspectionFailed;
    if (kind === 'console' || kind === 'network') {
      return authority.eventsReady ? { data: authority[kind].slice() } : inspectionFailed;
    }
    if (kind === 'dom' || kind === 'css' || kind === 'screenshot') {
      const data = await isolated(cdp, authority, revision, kind, request.selector);
      if (!data || !current(authority) || tabs.get(active).revision !== revision) return inspectionFailed;
      if (kind === 'screenshot') return screenshot(data, authority, revision);
      return inspectionData(kind, data);
    }
    const fresh = () => performance.now() - receivedAt < AGENT_INPUT_MS && current(authority) && tabs.get(active).revision === revision;
    if (!fresh()) return inspectionFailed;
    let point;
    if (kind === 'scroll') {
      const { cssVisualViewport: { clientWidth, clientHeight } } = await cdp('Page.getLayoutMetrics');
      point = [clientWidth / 2, clientHeight / 2];
    }
    if (!fresh() || !await inputAllowed(cdp, authority, revision, point) || !fresh()) return inspectionFailed;
    if (kind === 'text') await cdp('Input.insertText', { text: request.text });
    if (kind === 'scroll') await cdp('Input.dispatchMouseEvent', { type: 'mouseWheel', x: point[0], y: point[1],
      deltaX: request.dx, deltaY: request.dy });
    if (kind === 'key') {
      const event = keyEvent(request.key, 0);
      await cdp('Input.dispatchKeyEvent', { ...event, type: event.text ? 'keyDown' : 'rawKeyDown' });
      if (!fresh() || !await inputAllowed(cdp, authority, revision) || !fresh()) return inspectionFailed;
      await cdp('Input.dispatchKeyEvent', { ...event, type: 'keyUp', text: '' });
    }
    return { data: true };
  }

  async function operatePointer(view, seen, authority, revision, receivedAt) {
    const { op, target, origin, grant } = view;
    let { x, y } = view;
    if (!authority || pointerGrant !== authority) return false;
    if (grant !== authority.grant || target !== authority.target || origin !== authority.origin ||
        !seen || !displayed || active !== target || seen.target !== target ||
        seen.selection !== selection || seen.epoch !== authority.epoch || displayed.epoch !== seen.epoch ||
        displayed.width !== seen.width || displayed.height !== seen.height ||
        !Number.isFinite(x) || x < 0 || x >= seen.width || !Number.isFinite(y) || y < 0 || y >= seen.height) return false;
    const cdp = await session(target);
    const fresh = () => performance.now() - receivedAt < AGENT_INPUT_MS && current(authority) && tabs.get(active).revision === revision;
    const types = op === 'agentmove' ? ['mouseMoved'] : ['mousePressed', 'mouseReleased'];
    if (cef) {
      if (!seen.geometry) return false;
      x /= seen.geometry.zoom;
      y /= seen.geometry.zoom;
    }
    for (const type of types) {
      if (!fresh() || !await live(authority, revision) ||
          (cef && !sameCefGeometry(seen.geometry, await cefGeometry(cdp, tabs.get(target).frame, seen.width, seen.height))) ||
          !await inputAllowed(cdp, authority, revision, [x, y]) || !fresh()) return false;
      await cdp('Input.dispatchMouseEvent', type === 'mouseMoved' ? { type, x, y } :
        { type, x, y, button: 'left', clickCount: 1 });
    }
    return await live(authority, revision);
  }

  const annotationKey = (seen, routing, revision) =>
    JSON.stringify([routing?.owner, routing?.alias, seen.target, selection, seen.stamp, cef ? null : revision]);

  async function evaluateCefOverlay({ cdp, executionContextId, key }, command, data = {}) {
    const args = [command, { ...data, key }, privateNodes].map(value => JSON.stringify(value)).join(',');
    const { result, exceptionDetails } = await cdp('Runtime.evaluate', {
      contextId: executionContextId, expression: `(${liveAnnotationOverlay})(${args})`,
      awaitPromise: command === 'suspend', returnByValue: true, timeout: 750,
    });
    return !exceptionDetails && result?.value === true;
  }

  async function clearCefOverlay() {
    cefReview = undefined;
    const previous = cefOverlay;
    clearInterval(cefLeaseTimer);
    cefOverlay = cefLeaseTimer = undefined;
    if (previous) await evaluateCefOverlay(previous, 'off').catch(() => {});
  }

  async function syncCefOverlay(view) {
    cefReview = undefined;
    if (!view.active) return clearCefOverlay();
    const seen = displayed;
    const valid = () => !closed && !pointerGrant && seen?.live && displayed === seen &&
      seen.annotationRevision === annotationRevision && annotationsAvailable(tabs.get(active));
    if (!valid()) return;
    const cdp = await session(active, true);
    const { frameTree } = await cdp('Page.getFrameTree');
    const { frame } = frameTree;
    const key = annotationKey(seen);
    if (!valid() || !httpOrigin(frame.url) || frameStamp(frame) !== seen.stamp) return;
    // An existing same-document overlay measures its own DOM rects, so Cancel can remove a
    // mark before the dock's resize is remeasured. Hit and capture still require valid geometry.
    if (cefOverlay?.key !== key &&
        (!sameCefGeometry(seen.geometry, await cefGeometry(cdp, frame.id, seen.width, seen.height)) || !valid())) return;
    const { executionContextId } = await cdp('Page.createIsolatedWorld', { frameId: frame.id, worldName: 'ddg-native-annotation' });
    if (!valid() || seen.stamp !== await documentStamp(cdp) || !valid()) return;
    const binding = cefOverlay = { cdp, executionContextId, key };
    const url = frame.url + (frame.urlFragment ?? '');
    if (!await evaluateCefOverlay(binding, 'sync', { pins: view.pins, hits: view.hits, url }) || !valid()) {
      await clearCefOverlay();
    } else {
      cefLeaseTimer ??= setInterval(() => {
        if (!queued && !pointerGrant && cefOverlay) {
          run(() => cefOverlay && evaluateCefOverlay(cefOverlay, 'renew')).catch(() => {});
        }
      }, 2000).unref();
    }
  }

  async function annotate(view, seen, routing) {
    const { op, target, id, revision } = view;
    const reply = data => {
      const annotation = { id, ...(data ?? {}) };
      if (routing) return annotation;
      notify({ annotation });
    };
    const live = cef && seen?.live;
    const capture = op === 'annotationcapture';
    const review = routing && capture ? remoteReview : undefined;
    if (routing && (capture || (op === 'annotationhit' && view.pin))) remoteReview = undefined;
    const failed = pin => routing?.verify ? reply() : reply({ revision, failed_pin: pin });
    const confirm = live && op === 'annotationcheck';
    const reviewed = confirm ? cefReview : undefined;
    if (live && !confirm) cefReview = undefined;
    const frozen = !!reviewed || cef && !live && cefPreview?.annotationRevision === revision && cefPreview.stamp === seen?.stamp &&
      sameCefGeometry(cefPreview.geometry, seen?.geometry);
    const tabRevision = tabs.get(target)?.revision;
    const current = () => !closed && target === active && annotationsAvailable(tabs.get(target)) && displayed?.target === target &&
      seen?.target === target && seen.annotationRevision === annotationRevision &&
      displayed.width === seen.width && displayed.height === seen.height && displayed.stamp === seen.stamp &&
      displayed.captureId === seen.captureId && displayed.layout === seen.layout &&
      revision === annotationRevision && validViewport(seen) && (!live || (!pointerGrant && tabs.get(target)?.revision === tabRevision)) &&
      (!cef || sameCefGeometry(seen.geometry, displayed.geometry)) &&
      (cef || seen.layout === tabs.get(target)?.layout) &&
      (!seen.binding || (cast?.valid && cast === seen.binding && displayed.binding === cast)) &&
      (!routing || tabs.get(target)?.alias === routing.alias);
    if (!current() || (live && op === 'annotationhit' && !view.pin) || (confirm && reviewed?.seen !== seen)) return reply();
    if (routing?.verify && (review?.binding !== seen.binding || review.owner !== routing.owner ||
        review.id !== id || JSON.stringify(view.pins) !== review.pins)) return reply();
    try {
      const cdp = await session(target, true);
      const { frameTree } = await cdp('Page.getFrameTree');
      if (!current() || !httpOrigin(frameTree.frame.url) || seen.stamp !== frameStamp(frameTree.frame)) return reply();
      const geometry = cef && await cefGeometry(cdp, frameTree.frame.id, seen.width, seen.height);
      const samePage = async () => {
        const after = await cefGeometry(cdp, frameTree.frame.id, seen.width, seen.height);
        return sameCefView(geometry, after) && seen.stamp === await documentStamp(cdp) && current();
      };
      if (cef && (!(live ? sameCefGeometry : sameCefView)(seen.geometry, geometry) || !current())) return reply();
      if (confirm && !sameCefView(reviewed.geometry, geometry)) {
        cefReview = undefined;
        return reply();
      }
      if (op === 'annotationcheck' && !confirm) return reply({ revision });
      const { executionContextId } = await cdp('Page.createIsolatedWorld', {
        frameId: frameTree.frame.id, worldName: 'ddg-native-annotation',
      });
      if (!current()) return reply();
      // CEF advances its revision for geometry too; its frame stamp guards the document instead.
      const key = annotationKey(seen, routing, revision);
      if (live && op === 'annotationhit' && cefOverlay?.key !== key) return reply();
      const binding = { cdp, executionContextId, key };
      if (cef && capture && (live || cefOverlay) && (!await evaluateCefOverlay(binding, 'suspend') || !await samePage())) return reply();
      const read = async () => {
        const scope = JSON.stringify([cef ? null : seen.captureId, revision, seen.layout]);
        const coordinates = { ...view, live, frozen, key, scope, zoom: cef ? geometry.zoom : 1,
          width: seen.width, height: seen.height, ...(confirm && { pins: reviewed.pins }) };
        if (cef && op === 'annotationhit') {
          coordinates.x /= geometry.zoom;
          coordinates.y /= geometry.zoom;
        }
        const args = [confirm ? 'capture' : op.slice('annotation'.length), coordinates, privateNodes].map(value => JSON.stringify(value)).join(',');
        const { result, exceptionDetails } = await cdp('Runtime.evaluate', {
          contextId: executionContextId, expression: `(${annotationPage})(${args})`, returnByValue: true, timeout: 750,
        });
        return !exceptionDetails && current() && result.value;
      };
      const data = await read();
      if (confirm) {
        cefReview = undefined;
        if (!await samePage()) return reply();
        if (data?.failed_pin) return failed(data.failed_pin);
        return JSON.stringify(data) === reviewed.metadata ? reply({ revision }) : reply();
      }
      if (!data) return reply();
      if (data.failed_pin) {
        if (cef ? !await samePage() : seen.stamp !== await documentStamp(cdp) || !current()) return reply();
        return failed(data.failed_pin);
      }
      const scaleRect = bounds => bounds.map(n => Math.round(n * geometry.zoom));
      const scaleBounds = mark => ({ ...mark, bounds: scaleRect(mark.bounds) });
      if (op === 'annotationhit' || op === 'annotationreflow') {
        if (cef ? !await samePage() : seen.stamp !== await documentStamp(cdp) || !current()) return reply();
        if (op === 'annotationhit') {
          if (live && (!await evaluateCefOverlay(binding, 'accept', { pin: view.pin, id,
            scroll: [geometry.pageX, geometry.pageY].map(Math.round) }) || !current())) return reply();
          return reply({ revision, hit: cef ? scaleBounds(data) : data });
        }
        const [width, height] = data.viewport;
        if (width !== (cef ? geometry.cssWidth : seen.width) || height !== (cef ? geometry.cssHeight : seen.height)) return reply();
        const reflow = cef ? data.bounds.map(rect => {
          if (!rect) return null;
          const scaled = scaleRect(rect);
          return scaled[2] > 0 && scaled[3] > 0 && scaled.every(n => Math.abs(n) <= 16384) ? scaled : null;
        }) : data.bounds;
        remoteReview = undefined;
        return reply({ revision, reflow });
      }
      const metrics = async () => (await cdp('Page.getLayoutMetrics')).cssVisualViewport;
      const { pageX: x, pageY: y, scale } = cef ? { ...geometry, scale: 1 } : await metrics();
      if (!current() || scale !== 1 || data.viewport[0] !== (cef ? geometry.cssWidth : seen.width) ||
          data.viewport[1] !== (cef ? geometry.cssHeight : seen.height) ||
          Math.round(x) !== data.scroll[0] || Math.round(y) !== data.scroll[1]) return reply();
      const sameView = async () => {
        if (cef) return samePage();
        const after = await metrics();
        return after.pageX === x && after.pageY === y && after.scale === 1 &&
          seen.stamp === await documentStamp(cdp) && current();
      };
      const metadata = JSON.stringify(data);
      if (routing?.verify) {
        return review.metadata === metadata && await sameView() ? reply({ revision }) : reply();
      }
      const screenshot = async clip => (await cdp('Page.captureScreenshot', {
        format: 'png', fromSurface: true, captureBeyondViewport: true, clip,
      })).data;
      const stillMatches = async () => {
        const after = await read();
        if (!await sameView()) return {};
        if (after?.failed_pin) return { revision, failed_pin: after.failed_pin };
        return JSON.stringify(after) === metadata ? null : {};
      };
      const rasterScale = rasterLimit(seen.width, seen.height).scale;
      if (!await sameView()) return reply();
      const png = await screenshot(cef ? cefClip(geometry, rasterScale) :
        { x, y, width: seen.width, height: seen.height, scale: rasterScale });
      if (!pngMatches(png, seen.width, seen.height)) return reply();
      let changed = await stillMatches();
      if (changed) return reply(changed);
      const { clips, url, marks: sourceMarks, scroll } = data;
      const marks = cef ? sourceMarks.map(scaleBounds) : sourceMarks;
      let crops;
      if (!routing && clips) {
        crops = Array(marks.length).fill(null);
        let total = 0;
        for (const [i, rect] of clips.entries()) {
          if (!rect) continue;
          const [, , w, h] = marks[i].bounds;
          const factor = Math.min(1, 1024 / Math.max(w, h));
          const zoom = geometry?.zoom ?? 1;
          const [pageX, pageY, width, height] = rect;
          let crop;
          try {
            crop = await screenshot(cef ? cefClip({ pageX, pageY, width: width * zoom, height: height * zoom,
              zoom, dpr: geometry.dpr }, factor) : { x: pageX, y: pageY, width, height, scale: factor });
          } catch {
            return await sameView() ? failed(view.pins[i]) : reply();
          }
          changed = await stillMatches();
          if (changed) return reply(changed);
          const [pw, ph] = pngDimensions(crop);
          if (!integer(pw, 1, 1026) || !integer(ph, 1, 1026) ||
              Math.abs(pw - Math.max(1, Math.round(w * factor))) > 2 || Math.abs(ph - Math.max(1, Math.round(h * factor))) > 2 ||
              (total += crop.length) > 4_194_304) return failed(view.pins[i]);
          crops[i] = crop;
        }
      }
      if (live) cefReview = { seen, geometry, pins: view.pins, metadata };
      if (routing) remoteReview = { binding: seen.binding, owner: routing.owner, id, metadata, pins: JSON.stringify(view.pins) };
      return reply({ revision, capture: { url, viewport: [seen.width, seen.height], marks, png,
        scroll: cef ? [x, y].map(n => Math.round(n * geometry.zoom)) : scroll, ...(crops && { crops }) } });
    } catch { return reply(); }
  }

  function notApplied() {
    if (host) throw new Error('Browser action not applied');
  }

  async function navigate(cdp, url) {
    const result = await cdp('Page.navigate', { url });
    if (host && result.errorText) notApplied();
  }

  async function operate(view, seen) {
    const { op, target, x, y, dx, dy, text, key, modifiers } = view;
    if (op === 'new') {
      if (tabs.size >= MAX_TABS) return notApplied();
      const { targetId } = await send('Target.createTarget', { url: 'about:blank', background: true });
      register(targetId);
      return activate(targetId);
    }
    if (!tabs.has(target)) return notApplied();
    if (op === 'select') return activate(target);
    if (op === 'close') {
      // Keep Chrome alive after closing the last registered tab in the persistent runtime.
      if (host && tabs.size === 1) return notApplied();
      const result = await send('Target.closeTarget', { targetId: target });
      if (host && !result.success) return notApplied();
      forget(target);
      refreshStream();
      return;
    }
    // Recheck after earlier queued operations run.
    if (active !== target || ((!host || ['click', 'move', 'wheel', 'key', 'text'].includes(op)) &&
        (!seen || !displayed || seen.target !== target || seen.selection !== selection ||
        displayed.width !== seen.width || displayed.height !== seen.height))) return notApplied();
    const cdp = await session(target);
    const guard = () => host && (displayed !== seen || tabs.get(target)?.alias !== view.alias);
    if (host && (tabs.get(target)?.alias !== view.alias || (seen && seen.target === target &&
        (await documentStamp(cdp) !== seen.stamp || guard())))) return notApplied();
    if (['navigate', 'back', 'forward', 'reload'].includes(op)) {
      if (op === 'navigate') {
        const url = httpUrl(view.url);
        if (url) await navigate(cdp, url);
        else return notApplied();
      } else if (op === 'reload') await cdp('Page.reload');
      else {
        const { currentIndex, entries } = await cdp('Page.getNavigationHistory');
        const entry = entries[currentIndex + (op === 'back' ? -1 : 1)];
        if (!guard() && entry && (entry.url === 'about:blank' || httpUrl(entry.url))) {
          await cdp('Page.navigateToHistoryEntry', { entryId: entry.id });
        } else return notApplied();
      }
    } else if (op === 'text') {
      if (typeof text === 'string') await cdp('Input.insertText', { text });
    } else if (op === 'key') {
      const event = keyEvent(key, modifiers);
      if (!event) return notApplied();
      await cdp('Input.dispatchKeyEvent', { ...event, type: event.text ? 'keyDown' : 'rawKeyDown' });
      if (guard()) return notApplied();
      await cdp('Input.dispatchKeyEvent', { ...event, type: 'keyUp', text: '' });
    } else {
      if (!inside(seen, x, y)) return notApplied();
      if (op === 'move') await cdp('Input.dispatchMouseEvent', { type: 'mouseMoved', x, y });
      if (op === 'wheel' && Number.isFinite(dx) && Number.isFinite(dy)) {
        await cdp('Input.dispatchMouseEvent', { type: 'mouseWheel', x, y, deltaX: dx, deltaY: dy });
      }
      if (op === 'click') {
        for (const type of ['mousePressed', 'mouseReleased']) {
          if (guard()) return notApplied();
          await cdp('Input.dispatchMouseEvent', { type, x, y, button: 'left', clickCount: 1 });
        }
      }
    }
  }

  return {
    close,
    start(connection, initial) {
      chrome = connection;
      send = chrome.send;
      if (closed) return;
      chrome.disconnected?.then(close);
      offEvents = chrome.onEvent((method, params, sessionId) => {
        if (closed) return;
        if (method === 'Page.screencastFrame') return onScreencast(params, sessionId);
        if (method === 'Target.targetInfoChanged' && tabs.has(params.targetInfo.targetId)) refreshStream();
        if (pooled && method === 'Target.targetDestroyed' && tabs.has(params.targetId)) {
          forget(params.targetId);
          refreshStream();
        }
        if (method === 'Target.detachedFromTarget') {
          if (cast?.sessionId === params.sessionId) {
            const unexpected = cast.valid;
            cast = undefined;
            if (unexpected) invalidateStream();
            return;
          }
          for (const [target, tab] of tabs) {
            if (tab.sessionId !== params.sessionId) continue;
            resetSession(tab);
            if (target === active) {
              annotationRevision++;
              invalidatePointer();
              invalidateView();
            }
            break;
          }
          if (params.sessionId === pointerGrant?.observation) invalidatePointer();
          return;
        }
        const tab = tabs.get(active);
        if (sessionId && sessionId === tab?.sessionId &&
            ['Page.frameAttached', 'Page.frameDetached'].includes(method)) {
          tab.revision++;
          cefReview = undefined;
          if (!displayed?.live) annotationRevision++;
        }
        if (local && !cef && sessionId && sessionId === tab?.sessionId && params.frameId === tab.frame) {
          if (method === 'Page.frameStartedLoading') {
            tab.loading = true;
            invalidatePointer();
          } else if (method === 'Page.frameStoppedLoading') {
            tab.loading = false;
            refreshStream();
          }
        }
        if (host && method === 'Page.navigatedWithinDocument' && sessionId) {
          const candidate = [...tabs.values()].find(tab => tab.sessionId === sessionId);
          if (candidate) {
            candidate.alias = randomUUID();
            if (candidate === tab) invalidateView();
          }
        }
        if (method === 'Page.navigatedWithinDocument' && sessionId && sessionId === tab?.sessionId &&
            params.frameId === tab.frame) {
          tab.revision++;
          annotationRevision++;
          if (!host) {
            tab.epoch++;
            invalidatePointer();
            // Keep the subscription, but bind its next frame to the new URL and epoch.
            invalidateView();
          }
        }
        if (method === 'Page.frameNavigated' && sessionId && !params.frame.parentId) {
          for (const candidate of tabs.values()) {
            if (candidate.sessionId !== sessionId) continue;
            candidate.revision++;
            candidate.document++;
            candidate.frame = params.frame.id;
            if (local && !cef) candidate.loading = true;
            candidate.observedCommit = true;
            if (host) candidate.alias = randomUUID();
            candidate.origin = httpOrigin(params.frame.url);
            candidate.epoch++;
            if (candidate === tab) {
              annotationRevision++;
              invalidatePointer();
              invalidateView();
            }
            break;
          }
        }
        const authority = pointerGrant;
        if (sessionId && sessionId === authority?.observation && current(authority)) collect(authority, method, params);
      });
      register(initial);
      active = initial;
      ready.resolve();
    },
    activate: target => {
      if (tabs.has(target) && target !== active) invalidatePointer();
      return run(() => activate(target));
    },
    requestObservation: ({ target, request }) => run(async () => {
      if (!host || !validRequest(request) || !['dom', 'css', 'screenshot'].includes(request.kind)) return notApplied();
      const seen = displayed;
      const tab = tabs.get(active);
      if (!seen || !tab || seen.target !== active || seen.alias !== target || tab.alias !== target) return notApplied();
      const revision = tab.revision;
      const check = () => !closed && chrome.connected !== false && displayed === seen && active === seen.target &&
        tab.revision === revision && tab.alias === target;
      const cdp = await session(active, true);
      const { frameTree: { frame } } = await cdp('Page.getFrameTree');
      const origin = httpOrigin(frame.url);
      if (!check() || !origin || frameStamp(frame) !== seen.stamp) return notApplied();
      const data = await inspectFrame(cdp, frame, origin, request.kind, request.selector, null, check, true);
      if (!data) return inspectionFailed;
      const result = request.kind === 'screenshot' ? await projectScreenshot(send, data, check) : inspectionData(request.kind, data);
      return seen.stamp === await documentStamp(cdp) && check() &&
        Buffer.byteLength(JSON.stringify(result)) <= MAX_AGENT_RESULT ? result : inspectionFailed;
    }),
    requestAnnotation: ({ action, captureId, verify, owner }) => run(() => {
      const seen = displayed;
      const { op, id, target, revision, x, y, pin, pins, hits } = action ?? {};
      if (!host || !seen?.binding?.valid || seen.binding !== cast || seen.binding.wanted.captureId !== captureId ||
          seen.alias !== target || !validAnnotationId(id) || !validAnnotationId(revision) ||
          !['annotationhit', 'annotationcapture', 'annotationcheck', 'annotationreflow'].includes(op) ||
          !exact(action, ['op', ...fields[op]]) || (verify && op !== 'annotationcapture')) return notApplied();
      if (op === 'annotationhit' && (!integer(pin, 0, 8) || !inside(seen, x, y))) return notApplied();
      if (op === 'annotationcapture' && !validAnnotationPins(pins) ||
          op === 'annotationreflow' && !validReflow(pins, hits)) return notApplied();
      return annotate({ ...action, target: seen.target }, seen, { alias: target, verify, owner });
    }),
    request: view => run(async () => {
      const op = view?.op;
      if (!host || closed || typeof op !== 'string' || !Object.hasOwn(fields, op) ||
          op.startsWith('agent') || op.startsWith('annotation')) throw new Error('Unsupported browser view command');
      const isFrame = op === 'frame' || op === 'probe';
      const expected = isFrame && Object.hasOwn(view, 'captureId') ? [...fields[op], 'captureId'] : fields[op];
      if (!exact(view, ['op', ...expected]) ||
          (expected.includes('target') && (typeof view.target !== 'string' || !/^[!-~]{1,64}$/.test(view.target))) ||
          (expected.includes('url') && (!bytes(view.url, 2048) || /[\p{Cc}]/u.test(view.url) || !httpUrl(view.url))) ||
          (expected.includes('text') && typeof view.text !== 'string') ||
          (expected.includes('key') && !keyEvent(view.key, view.modifiers)) ||
          (op === 'wheel' && (!Number.isFinite(view.dx) || !Number.isFinite(view.dy)))) return notApplied();
      if (op === 'stream' || op === 'unstream') return streamCommand(view);
      if (isFrame) {
        if (!validViewport(view) || (expected.includes('captureId') &&
            !integer(view.captureId, 1, Number.MAX_SAFE_INTEGER))) return notApplied();
        initialAvailable = false;
        const request = framePending = { captureId: view.captureId };
        try {
          return await capture(view.width, view.height, op === 'probe', request) ?? notApplied();
        } finally {
          if (framePending === request) framePending = undefined;
        }
      }
      if (op === 'initialnavigate') {
        if (!initialAvailable) return notApplied();
        initialAvailable = false;
        await navigate(await session(active), httpUrl(view.url));
      } else {
        initialAvailable = false;
        if (expected.includes('target')) {
          const target = [...tabs].find(([, tab]) => tab.alias === view.target)?.[0];
          if (!target) return notApplied();
          await operate({ ...view, target, alias: view.target }, displayed);
        } else await operate(view, displayed);
      }
    }),
    receive(line) {
      if (host || Buffer.byteLength(line) + 1 > MAX_VIEW_CONTROL) return false;
      let frame;
      try { frame = JSON.parse(line); } catch { return false; }
      if (!frame || Object.keys(frame).length !== 1 || !Object.hasOwn(frame, 'view')) return false;
      const view = frame.view;
      if (closed || !view || typeof view.op !== 'string' || !Object.hasOwn(fields, view.op)) return true;
      // CEF owns navigation and user input. This worker only owns the policy operations.
      if (cef && !['probe', 'frame'].includes(view.op) && !/^(agent|annotation)/.test(view.op)) return true;
      const liveFrame = view.op === 'annotationlive';
      const overlay = view.op === 'annotationoverlay';
      if ((liveFrame || overlay) && (!cef || !local)) return true;
      const explicitMode = view.op === 'agentgrant' && Object.hasOwn(view, 'mode');
      const isFrame = view.op === 'frame' || view.op === 'probe' || liveFrame;
      const correlated = liveFrame || pooled && isFrame && Object.hasOwn(view, 'captureId');
      const expected = explicitMode ? [...fields.agentgrant, 'mode'] : correlated && !liveFrame
        ? [...fields[view.op], 'captureId'] : fields[view.op];
      if (Object.keys(view).length !== expected.length + 1 || !expected.every(key => Object.hasOwn(view, key)) ||
          (expected.includes('target') && !targetId(view.target))) return true;
      const motion = pooled && (view.op === 'move' || view.op === 'wheel');
      if (!motion) pendingMotion = undefined;
      if (view.op === 'initialnavigate') {
        if (!initialAvailable) return true;
        initialAvailable = false;
        const url = httpUrl(view.url);
        if (url) run(async () => {
          const cdp = await session(active);
          await cdp('Page.navigate', { url });
        }).catch(() => {});
        return true;
      }
      if (overlay) {
        if (typeof view.active === 'boolean' && validOrderedPairs(view.pins, view.hits)) {
          run(() => syncCefOverlay(view)).catch(() => {});
        }
        return true;
      }
      if (!liveFrame && view.op.startsWith('annotation')) {
        const { op, id, target, x, y, pin, revision, pins, hits } = view;
        if (!local || !validAnnotationId(id)) return true;
        const seen = displayed;
        const valid = validAnnotationId(revision) && (op === 'annotationhit'
          ? integer(pin, 0, 8) && inside(seen, x, y)
          : op === 'annotationcheck' || (op === 'annotationreflow' ? validReflow(pins, hits) : validAnnotationPins(pins)));
        if (!valid || annotationBusy || seen?.target !== target) notify({ annotation: { id } });
        else {
          annotationBusy = true;
          run(() => annotate(view, seen)).catch(() => {}).finally(() => { annotationBusy = false; });
        }
        return true;
      }
      if (view.op === 'stream' || view.op === 'unstream') {
        if (pooled) streamCommand(view);
        return true;
      }
      if (view.op !== 'agentstop') initialAvailable = false;
      if (isFrame) {
        if ((view.op === 'probe' && !pooled) || (framePending && (!correlated || framePending.captureId === view.captureId)) ||
            (correlated && !integer(view.captureId, 1, Number.MAX_SAFE_INTEGER)) ||
            !validViewport(view)) return true;
        const request = framePending = { captureId: view.captureId, live: liveFrame };
        run(() => capture(view.width, view.height, view.op === 'probe', request)).catch(() => {
          if (!closed && framePending === request && chrome?.connected !== false) captureFailed();
        }).finally(() => {
          if (framePending === request) framePending = undefined;
        });
        return true;
      }
      // Grant transitions must not wait behind queued capture or input work.
      if (view.op === 'agentstop') {
        invalidatePointer(false);
        return true;
      }
      if (view.op === 'agentgrant') {
        const { grant, target, origin, epoch, mode } = view;
        if (!grantId(grant)) return true;
        invalidatePointer();
        if (explicitMode && mode !== 'observe' && mode !== 'control') {
          notifyPointer({ grant });
          return true;
        }
        if (active === target && displayed?.target === target && !tabs.get(target)?.loading && typeof origin === 'string' &&
            origin === displayed.origin && Number.isSafeInteger(epoch) && epoch === displayed.epoch &&
            epoch === tabs.get(target)?.epoch) {
          const authority = pointerGrant = { grant, target, origin, epoch, mode, sequence: 0,
            ...(cef ? { stamp: displayed.stamp } : local ? { url: displayed.url } : {}) };
          cefReview = undefined;
          if (cefOverlay) run(clearCefOverlay).catch(() => {});
          if (mode) {
            Object.assign(authority, { console: [], network: [], requests: new Map(), networkSequence: 0 });
            run(() => observeEvents(authority)).catch(() => {});
          }
        } else notifyPointer({ grant });
        return true;
      }
      if ((view.op === 'select' && tabs.has(view.target) && view.target !== active) || view.op === 'new' ||
          (view.op === 'close' && view.target === active)) invalidatePointer();
      const seen = displayed;
      const authority = pointerGrant;
      if (view.op === 'agentrequest') {
        if (!authority || !authority.mode || !current(authority) || view.grant !== authority.grant ||
            view.target !== authority.target || view.origin !== authority.origin ||
            !Number.isSafeInteger(view.sequence) || view.sequence <= authority.sequence) return true;
        authority.sequence = view.sequence;
        const revision = tabs.get(authority.target).revision;
        const receivedAt = performance.now();
        run(async () => {
          let result = inspectionFailed;
          try {
            const request = view.request;
            if (await live(authority, revision) && validRequest(request) &&
                (authority.mode === 'control' || !['text', 'key', 'scroll'].includes(request.kind))) {
              result = await operateAgent(request, authority, revision, receivedAt);
            }
          } catch { /* Do not copy CDP errors or page data into failures. */ }
          try { if (!await live(authority)) return; } catch { return; }
          if (!current(authority)) return;
          if (tabs.get(active).revision !== revision || Buffer.byteLength(JSON.stringify(result)) > MAX_AGENT_RESULT) result = inspectionFailed;
          notify({ agent: { grant: authority.grant, sequence: view.sequence, result } });
        });
        return true;
      }
      if (view.op === 'agentmove' || view.op === 'agentclick') {
        if (!authority || !current(authority) || view.grant !== authority.grant ||
            !Number.isSafeInteger(view.sequence) || view.sequence <= authority.sequence) return true;
        authority.sequence = view.sequence;
        const revision = tabs.get(authority.target).revision;
        const receivedAt = performance.now();
        run(async () => {
          let dispatched = false;
          try { dispatched = authority.mode !== 'observe' && await operatePointer(view, seen, authority, revision, receivedAt); } catch { /* no page data in logs */ }
          if (current(authority)) notifyPointer({ grant: view.grant, sequence: view.sequence,
            dispatched: dispatched && tabs.get(active).revision === revision });
        });
        return true;
      }
      if (motion) queueMotion(view, seen, authority);
      else run(() => operate(view, seen)).catch(() => {
        // Tabs can close or navigate between discovery and CDP response. Never log page data.
      });
      return true;
    },
  };
}

function cefPrivate(input, output) {
  const maxReply = 8 * 1024 * 1024;
  const pending = new Map();
  let listen, id = 0, parts = [], size = 0;
  const chrome = {
    connected: true,
    onEvent(callback) {
      listen = callback;
      return () => { listen = undefined; };
    },
    async send(method, params = {}, session) {
      if (!chrome.connected || session !== CEF_SESSION || !CEF_METHODS.has(method)) throw new Error('Private CEF command denied');
      const key = ++id;
      const line = JSON.stringify({ cef: { id: key, method, params } }) + '\n';
      if (Buffer.byteLength(line) > 1024 * 1024) throw new Error('Private CEF command too large');
      const { promise, resolve, reject } = Promise.withResolvers();
      const timer = setTimeout(stop, 5000);
      pending.set(key, { resolve, reject, timer });
      output.write(line, error => { if (error) stop(); });
      return promise;
    },
  };
  const view = createEmbeddedView(output, { pooled: true, local: true, cef: true, onOverflow: stop });
  function stop() {
    if (!chrome.connected) return;
    chrome.connected = false;
    view.close();
    for (const request of pending.values()) {
      clearTimeout(request.timer);
      request.reject(new Error('Private CEF pipe closed'));
    }
    pending.clear();
    parts = [];
    input.destroy();
  }
  function receive(line) {
    let frame;
    try { frame = JSON.parse(line); } catch { return; }
    if (exact(frame, ['view'])) {
      view.receive(line);
    } else if (exact(frame, ['cef']) && frame.cef && !Object.hasOwn(frame.cef, 'sessionId')) {
      const message = frame.cef;
      if (Object.hasOwn(message, 'id')) {
        const request = pending.get(message.id);
        if (!request) return;
        clearTimeout(request.timer);
        pending.delete(message.id);
        if (message.error || !message.result || typeof message.result !== 'object') request.reject(new Error('Private CEF command failed'));
        else request.resolve(message.result);
      } else if (CEF_EVENTS.has(message.method) && message.params && typeof message.params === 'object') {
        listen?.(message.method, message.params, CEF_SESSION);
      }
    }
  }
  input.on('data', chunk => {
    for (let start = 0; chrome.connected && start < chunk.length;) {
      const end = chunk.indexOf(10, start);
      const part = chunk.subarray(start, end < 0 ? chunk.length : end);
      size += part.length;
      if (size + 1 > maxReply) return stop();
      parts.push(part);
      if (end < 0) break;
      const line = Buffer.concat(parts, size).toString('utf8');
      parts = [];
      size = 0;
      receive(line);
      start = end + 1;
    }
  });
  input.on('end', stop);
  input.on('error', stop);
  output.on('close', stop);
  output.on('error', stop);
  view.start(chrome, CEF_TARGET);
}

if (process.argv[1] && import.meta.url === pathToFileURL(process.argv[1]).href && process.argv[2] === '--cef-private') {
  cefPrivate(process.stdin, process.stdout);
}
