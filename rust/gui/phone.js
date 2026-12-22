// Phone layout (Snapseed style). Loaded after app.js, which keeps the
// connection, the settings and the export; this file only adds another way to
// use them on a phone: drag left or right on the picture to change a value,
// up or down to choose the setting. The settings stay in the (hidden) panel
// of the computer page, so both pages work the same way underneath.
// "?phone=1" and "?phone=0" in the address force the layout on or off.
"use strict";

(() => {
const forced = new URLSearchParams(location.search).get("phone");
// Tablets keep the computer layout.
const isPhone = forced !== null ? forced === "1" : matchMedia("(pointer: coarse) and (max-width: 700px), (pointer: coarse) and (max-height: 500px)").matches;
if (!isPhone) return;
document.body.classList.add("phone");

// --------------------------------------------------------------- settings
// Each setting: label, lowest and highest value, and for some:
//   step   smallest change (1 when left out)
//   log    moves in proportion: the same drag doubles 100 or 1000
//   zero   word shown for 0
//   live   sent during the drag, with no new build (the program adds or cuts shapes)
//   video  only for videos: never builds a still picture again
//   exact  a typed value keeps its decimals (23.976)
const ITEMS = {
  count: { label: "Shapes", lo: 1, hi: 5000, log: true, live: true },
  alpha: { label: "Alpha", lo: 0, hi: 255, zero: "auto" },
  work_size: { label: "Working size", lo: 64, hi: 1024, step: 32 },
  background: { label: "Background" },
  c_max_size: { label: "Largest size %", lo: 0, hi: 100, zero: "off" },
  c_min_size: { label: "Smallest size %", lo: 0, hi: 50, zero: "off" },
  c_shrink: { label: "Big shapes first" },
  c_grid: { label: "Grid cells", lo: 0, hi: 128, zero: "off" },
  c_angle: { label: "Direction" },
  c_angle_deg: { label: "Angle", lo: 0, hi: 180 },
  c_angle_step: { label: "Step (degrees)", lo: 1, hi: 90 },
  c_x: { label: "Spot across %", lo: 0, hi: 100 },
  c_y: { label: "Spot down %", lo: 0, hi: 100 },
  c_min_ratio: { label: "At least this long", lo: 0, hi: 20, step: 0.5, zero: "off" },
  c_max_ratio: { label: "At most this long", lo: 0, hi: 20, step: 0.5, zero: "off" },
  c_area: { label: "Painted area" },
  "mask-brush": { label: "Brush size", lo: 2, hi: 40 },
  stop_match: { label: "Stop at match %", lo: 0, hi: 99, zero: "off" },
  stop_floor: { label: "Lowest score", lo: 0, hi: 0.1, step: 0.001, zero: "off" },
  min_count: { label: "Fewest shapes", lo: 0, hi: 1000, step: 10 },
  metric: { label: "Score" },
  chains: { label: "Chains", lo: 1, hi: 128, log: true },
  random: { label: "Random tries", lo: 10, hi: 10000, log: true },
  age: { label: "Age", lo: 10, hi: 2000, log: true },
  k: { label: "Mutations per round", lo: 1, hi: 256, log: true },
  seed_lock: { label: "Keep the same seed" },
  frames: { label: "Mode", video: true },
  reuse_add: { label: "New shapes", video: true },
  reuse_new: { label: "New per frame", lo: 1, hi: 1000, log: true, video: true },
  reuse_nudge: { label: "Move reused shapes", video: true },
  realtime: { label: "Real time", video: true },
  bg_save: { label: "Save in background", video: true },
  loop_video: { label: "Loop video", video: true },
  seq_fps: { label: "Frame rate", lo: 1, hi: 60, video: true, exact: true },
};
for (const [id, it] of Object.entries(ITEMS)) it.id = id;
// Each tool: name, icon (24 x 24 line drawing), settings in list order.
const TOOLS = [
  ["Tune", "M4 7h9M17 7h3M4 17h3M11 17h9M15 4.5v5M9 14.5v5", ["count", "alpha", "work_size", "background"]],
  ["Size", "M3 13h8v8H3zM14 10h5v5h-5zM19 3h2v2h-2z", ["c_max_size", "c_min_size", "c_shrink", "c_grid"]],
  ["Direction", "M4 20L20 4M12 4h8v8", ["c_angle", "c_angle_deg", "c_angle_step", "c_x", "c_y"]],
  ["Stretch", "M2 9h20v6H2zM6 4v2M6 18v2M18 4v2M18 18v2", ["c_min_ratio", "c_max_ratio"]],
  ["Paint area", "M14 4l6 6l-9 9H5v-6zM11 7l6 6", ["mask-brush", "c_area"]],
  ["Stop", "M8 3h8l5 5v8l-5 5H8l-5-5V8z", ["stop_match", "stop_floor", "min_count"]],
  ["Search", "M10 4a6 6 0 1 0 0 12a6 6 0 1 0 0-12M15 15l6 6", ["metric", "chains", "random", "age", "k", "seed_lock"]],
  ["Video", "M3 5h18v14H3zM10 9l5 3l-5 3z", ["frames", "reuse_add", "reuse_new", "reuse_nudge", "realtime", "bg_save", "loop_video", "seq_fps"]],
];
const PAINT = TOOLS.find((t) => t[0] === "Paint area"), DIRECTION = TOOLS.find((t) => t[0] === "Direction");
const isVideo = () => !!st && st.kind === "video";
const isStill = () => !!st && st.kind === "image" && !st.camera;

// What is on the hidden panel. The seed and the frames mode included.
const fieldValue = (id) => {
  const e = $(id);
  if (e.type === "checkbox") return e.checked ? 1 : 0;
  return id === "background" || e.tagName === "SELECT" ? e.value : Number(e.value) || 0;
};
// The choices of a setting that is a list, as [value, text], or null.
function choices(it) {
  const e = $(it.id);
  if (e.type === "checkbox") return [[0, "Off"], [1, "On"]];
  if (e.tagName === "SELECT") return [...e.options].map((o) => [o.value, o.text]);
  if (it.id !== "background") return null;
  const now = e.value, list = [["", "Average color"], ["000000", "Black"], ["ffffff", "White"]];
  if (!list.some(([v]) => v === now.replace("#", "").toLowerCase())) list.push([now, now]);
  return list;
}
// A setting that does nothing now is left out of the list.
function active(id) {
  const v = fieldValue, angle = v("c_angle");
  switch (id) {
    case "c_angle_deg": return angle === "fixed" || angle === "steps";
    case "c_angle_step": return angle === "steps";
    case "c_x": case "c_y": return angle === "toward" || angle === "around";
    case "stop_floor": case "min_count": return v("stop_match") > 0 && !$("stop_match").disabled;
    case "stop_match": return !$("stop_match").disabled;
    case "reuse_add": case "reuse_nudge": return v("frames") === "reuse";
    case "reuse_new": return v("frames") === "reuse" && v("reuse_add") === "fixed";
    case "realtime": case "loop_video": return v("frames") === "build";
    case "bg_save": return v("frames") !== "fresh";
    case "seq_fps": return !!(st && st.video && st.video.sequence);
  }
  return true;
}
const itemsOf = (t) => t[2].filter(active).map((id) => ITEMS[id]);
// Why a tool cannot be used now, or "".
function blocked(t) {
  const mode = fieldValue("mode");
  if (t[0] === "Video") return isVideo() ? "" : "This is only for videos.";
  if (t === DIRECTION && !["0", "5", "6", "7"].includes(mode)) return "Only rotated rectangles, rotated ellipses, curves and Combo can lean. Pick one of them under Shapes.";
  if (t[0] === "Stretch" && !["0", "2", "3", "5", "7"].includes(mode)) return "Only rectangles and ellipses can be stretched. Pick one of them, or Combo, under Shapes.";
  if (t === PAINT && maskFileOn) return "A mask file is in use. Remove it in the menu first.";
  if (t === PAINT && keyedElsewhere("mask")) return keyedText("The painted area");
  return itemsOf(t).length ? "" : "This has no effect now.";
}

// A setting with keyframes takes its values from them, so a change away from
// a keyframe would be lost. On a keyframe, app.js stores the change in it.
const keyedElsewhere = (id) => keyState(id) === "anim";
const keyedText = (what) => what + " has keyframes. Move the playhead onto a diamond to change it there.";
function keyChanged() { if (!st.playing) note("Keyframe changed. Press Play to build the rest."); }

// A value that the finger is changing, not in use yet.
let pend = null, pendTimer = 0, pendFrame = 0;
const getVal = (it) => (pend && pend.it === it ? pend.v : fieldValue(it.id));
function showVal(it) {
  const v = getVal(it), list = choices(it);
  if (list) { const c = list.find(([x]) => x === v || (it.id === "background" && x === String(v).replace("#", "").toLowerCase())); return c ? c[1] : String(v); }
  return v === 0 && it.zero ? it.zero : String(Number(v.toFixed(3)));
}
// The finger moved. Shape count: in use at the next screen frame. The other
// settings start the picture again, so they wait until the finger rests for
// a moment or lifts.
function setVal(it, v) {
  if (pend && pend.it !== it) flush();
  if (getVal(it) === v) return;
  if (keyedElsewhere(it.id)) { note(keyedText(it.label)); return; }
  pend = { it, v };
  if (it.live) { if (!pendFrame) pendFrame = requestAnimationFrame(flush); }
  else if (it.id !== "frames") { clearTimeout(pendTimer); pendTimer = setTimeout(flush, 250); }   // "frames" can ask a question
  drawBar();
}
function flush() {
  clearTimeout(pendTimer);
  cancelAnimationFrame(pendFrame);
  pendFrame = 0;
  if (!pend) return;
  const { it, v } = pend;
  pend = null;
  if (fieldValue(it.id) !== v) putVal(it, v);
  drawBar();
}
function putVal(it, v) {
  if (it.id === "mask-brush") { $("mask-brush").value = v; return; }
  setField(it.id, it.id === "stop_match" && v === 0 ? "" : v);
  if (keyState(it.id)) keyChanged();
  else if (!it.live && !it.video) rebuild();
  else if (it.live && isStill() && st.keys.viewing) send({ t: "play" });
}
function defaultOf(it) {
  if (it.id === "mask-brush") return 12;
  if (it.id === "seed_lock") return 0;
  if (it.id === "frames") return "fresh";
  const d = defaults ? defaults[it.id] : undefined;
  return d === undefined ? getVal(it) : typeof d === "boolean" ? Number(d) : $(it.id).tagName === "SELECT" ? String(d) : d;
}

// Settings act on new shapes only. On the phone a still picture starts again
// after each change, so the change shows on the whole picture. The menu can
// turn that off.
const KEEP = "phone-keep-shapes";
const keeps = () => localStorage.getItem(KEEP) === "1";
function rebuild() {
  if (isStill() && st.ready && !st.render && !keeps()) send({ t: "restart" });
}

// ---------------------------------------------------------- undo and redo
// Each step is all settings, the painted area and the seed before a change.
// Left out: the export choices, which do not change the picture, and
// settings with keyframes. A step that replaced the keyframes (a recipe, a
// slot, the default settings) also has the whole recipe from before it.
let undos = [], redos = [], histFile = null, stepping = false;
const EXPORT = ["export_fmt", "name_pattern", "frame_digits", "frame_start", "out_preset", "out_w", "out_h"];
const notInUndo = () => EXPORT.concat(isStill() ? Object.keys(st.keys.tracks) : []);
const maskKeyed = () => isStill() && "mask" in st.keys.tracks;
const copyCanvas = (c) => { if (!c) return null; const n = document.createElement("canvas"); n.width = c.width; n.height = c.height; n.getContext("2d").drawImage(c, 0, 0); return n; };
function now() {
  return { s: readSettings(), seed: st.seed || "", mask: copyCanvas(maskData), bits: maskData ? maskData.toDataURL() : "",
    // With a mask file the checkbox belongs to that file.
    invert: maskFileOn ? paintInvert : $("mask-invert").checked };
}
function sameLook(a, b) {
  const look = (s) => { const o = { ...s }; for (const k of notInUndo()) delete o[k]; return JSON.stringify(o); };
  return look(a.s) === look(b.s) && (maskKeyed() || (a.bits === b.bits && a.invert === b.invert));
}
function keep(before) { undos.push(before); if (undos.length > 50) undos.shift(); redos = []; update(); }
async function restore(was) {
  const cur = readSettings();
  if (isVideo() && (cur.build_on !== was.s.build_on || cur.reuse !== was.s.reuse) && st.has_work &&
      !(await ask("switch-frames", "Switching this clears the shapes of every frame. Go on?"))) return false;
  if (was.recipe) { restoreRecipe(was, cur); return true; }
  const s = { ...was.s };
  for (const k of notInUndo()) if (k in s) s[k] = cur[k];
  if (!maskFileOn && !maskKeyed() && (was.bits !== (maskData ? maskData.toDataURL() : "") || was.invert !== $("mask-invert").checked)) {
    maskData = copyCanvas(was.mask);
    $("mask-invert").checked = was.invert;
    sendMask();
  }
  lastEdit = 0;
  fillSettings(s);
  lastEdit = Date.now();
  if (isStill() && !keeps() && was.seed) {
    // The same seed makes the same shapes. After that the seed is free again.
    send({ t: "settings", s: { ...s, seed: was.seed } });
    send({ t: "restart" });
  }
  send({ t: "settings", s });
  drawOverlay();
  return true;
}
// The program puts back settings, painted area and keyframes together.
function restoreRecipe(was, cur) {
  const s = { ...was.recipe.settings }, image = st.kind === "image";
  for (const k of EXPORT) s[k] = cur[k];
  lastEdit = 0;
  send({ t: "recipe", r: { ...was.recipe, settings: image && was.seed ? { ...s, seed: was.seed } : s } });
  if (!image) return;
  if (was.seed) send({ t: "settings", s });   // the seed is free again
  // From shape 0, so that the keyframes there are used again.
  send({ t: "shape_view", at: 0 });
  send({ t: "play" });
}
async function step(from, to) {
  if (!from.length || st.render || stepping) return;
  stepping = true;
  try {
    closeSlot();
    const was = from[from.length - 1], cur = now();
    if (was.recipe) cur.recipe = await currentRecipe();
    // Another file can be loaded during the wait: then the lists are new.
    if (from[from.length - 1] !== was || !(await restore(was)) || from[from.length - 1] !== was) return;
    from.pop();
    to.push(cur);
  } finally { stepping = false; }
  update();
}
// A slot or a recipe is about to be used. "detail" is the recipe until now.
document.addEventListener("pg-before-change", (e) => keep({ ...now(), recipe: e.detail }));

// --------------------------------------------------------------- the page
function el(tag, cls, html = "") {
  const e = document.createElement(tag);
  if (cls) e.className = cls;
  e.innerHTML = html;
  return e;
}
const svg = (d) => '<svg viewBox="0 0 24 24"><path d="' + d + '"/></svg>';
const I = {
  open: svg("M3 6h6l2 2h10v11H3z"), undo: svg("M8 5L4 9l4 4M4 9h10a5 5 0 0 1 0 10H9"), redo: svg("M16 5l4 4l-4 4M20 9H10a5 5 0 0 0 0 10h5"),
  compare: svg("M3 5h18v14H3zM12 3v18M6 15l3-4"), menu: svg("M12 5h.01M12 12h.01M12 19h.01"), no: svg("M6 6l12 12M18 6L6 18"), yes: svg("M4 12l6 6L20 6"),
  list: svg("M4 7h9M17 7h3M4 17h3M11 17h9M15 4.5v5M9 14.5v5"), reset: svg("M5 5v5h5M5.5 10a7.5 7.5 0 1 1-1 5"),
  play: svg("M7 4l13 8l-13 8z"), pause: svg("M8 5v14M16 5v14"), again: svg("M19 5v5h-5M18.5 10a7.5 7.5 0 1 0 1 5"),
  flip: svg("M4 11a8 8 0 0 1 14-4l2 2M20 4v5h-5M20 13a8 8 0 0 1-14 4l-2-2M4 20v-5h5M12 9.5a2.5 2.5 0 1 0 0 5a2.5 2.5 0 1 0 0-5"),
  erase: svg("M9 19l-5-5L14 4l6 6l-9 9zM9 9l6 6M9 19h11"), invert: svg("M12 4a8 8 0 1 0 0 16a8 8 0 1 0 0-16M12 4v16M12 8h3.5M12 12h8M12 16h3.5"), clear: svg("M4 7h16M9 7V4h6v3M6 7l1 13h10l1-13"),
};
const button = (icon, label, act) => { const b = el("button", "ph-ib", icon); b.title = label; b.setAttribute("aria-label", label); if (act) b.onclick = act; return b; };

const stage = $("stage"), viewEl = $("view");
const top_ = el("div"), bottom = el("div");
top_.id = "ph-top"; bottom.id = "ph-bottom";
stage.insertBefore(top_, viewEl);
stage.insertBefore(bottom, viewEl.nextSibling);

// Home: top bar and tabs.
const homeTop = el("div", "ph-row ph-home");
const bOpen = button(I.open, "Open a file", () => openBrowser());
const bUndo = button(I.undo, "Undo", () => step(undos, redos));
const bRedo = button(I.redo, "Redo", () => step(redos, undos));
const bPlain = button(I.compare, "Hold: the original picture");
const bMenu = button(I.menu, "Menu", () => (layer === "menu" ? back() : go("menu")));
homeTop.append(bOpen, el("span", "grow"), bUndo, bRedo, bPlain, bMenu);
const tabs = el("div", "ph-row ph-tabs ph-home");
const tab = (id, text) => { const b = el("button", "", text); b.id = "ph-tab-" + id; b.onclick = () => (layer === id ? back() : go(id)); tabs.append(b); return b; };
const tabsList = { shapes: tab("shapes", "Shapes"), tools: tab("tools", "Tools"), export: tab("export", "Export") };

// Play, the timeline of the computer page, and Restart. While the camera runs,
// Restart is the switch between the front and the back camera.
const playRow = el("div"); playRow.id = "ph-play";
const bPlay = button(I.play, "Play", () => $("play").onclick());
const camOn = () => !!cam.stream || cam.starting;
const bAgain = button(I.again, "Start the picture again", () => (camOn() ? flipCamera() : $("restart").onclick()));
const said = el("span", "said");
playRow.append(bPlay, $("timeline-row"), said, bAgain);
const renderRow = el("div"); renderRow.id = "ph-render"; renderRow.hidden = true;
const bCancel = el("button", "danger", "Cancel"); bCancel.onclick = () => doRender();
renderRow.append($("render-row"), bCancel);

// In a tool: value bar, and cancel, list, reset, accept. Painting has its own row.
const valueBar = el("button", "ph-tool", '<span class="n"></span><span class="v"></span><span class="track"><i></i></span>');
valueBar.id = "ph-value";
const keepB = () => button(I.yes, "Keep", () => back()), noB = () => button(I.no, "Cancel", () => back("cancel"));
const listB = () => button(I.list, "Settings", () => (listOn ? hideList() : showList(true)));
const toolRow = el("div", "ph-row ph-tool ph-drag");
toolRow.append(noB(), listB(), button(I.reset, "Reset this setting", () => { if (item) { setVal(item, defaultOf(item)); flush(); } }), keepB());
const paintRow = el("div", "ph-row ph-paint");
const bErase = button(I.erase, "Erase", () => { $("mask-erase").checked = !$("mask-erase").checked; update(); });
const bInvert = button(I.invert, "Swap painted and not painted", () => { $("mask-invert").checked = !$("mask-invert").checked; $("mask-invert").onchange(); update(); });
const bClear = button(I.clear, "Clear the area", () => { $("mask-clear").onclick(); update(); });
paintRow.append(noB(), bErase, bInvert, bClear, listB(), keepB());
top_.append(homeTop, valueBar);

// Strip of shape kinds, above the timeline.
const strip = el("div", "", '<div class="cells"></div>');
strip.id = "ph-strip";
bottom.append(strip, renderRow, playRow, tabs, toolRow, paintRow);

// Over the picture: the picture before this tool, list, compare.
const beforePic = el("img"); beforePic.id = "ph-before"; beforePic.hidden = true; beforePic.alt = "";
const listBox = el("div", "", '<div class="rows"></div>'); listBox.id = "ph-list"; listBox.hidden = true;
const bBefore = button(I.compare, "Hold: the picture before this tool"); bBefore.id = "ph-cmp";
// While a slot is shown. The small x on a slot is hidden: a tap on the slot
// hit it too easily.
const useSlot = el("div", "", '<button class="primary">Use these settings</button><button>Delete</button>'); useSlot.id = "ph-use"; useSlot.hidden = true;
useSlot.firstChild.onclick = () => applySlot(viewing);
useSlot.lastChild.onclick = () => { emptySlot(viewing); update(); };
const toast = el("div"); toast.id = "ph-toast"; toast.hidden = true;
viewEl.append(beforePic, listBox, bBefore, useSlot, toast);

$("pick-browse").textContent = "Open a file on the PC";
$("pick").textContent = "Upload from this phone";
$("pick-camera").textContent = "Use the camera";
// Android greys out save files when the picker has a file type filter.
$("settings-file").removeAttribute("accept");

// Sheets that come up from the bottom: tools, export, menu.
const sheets = {};
function sheet(id) {
  const s = el("div", "ph-sheet"); s.hidden = true;
  const box = el("div", "box"); s.append(box);
  s.onclick = (e) => { if (e.target === s) back(); };
  document.body.append(s);
  sheets[id] = s;
  return box;
}
const toolBox = sheet("tools"); toolBox.classList.add("grid");
const toolTiles = TOOLS.map((t) => {
  const b = el("button", "", svg(t[1]) + "<span></span>");
  b.lastChild.textContent = t[0];
  b.onclick = () => { const why = blocked(t); if (why) note(why); else go("tool", t); };
  toolBox.append(b);
  return b;
});
// A line in a sheet. "hint" can be a function: it is asked again each time.
const lines = [];
function line(box, text, hint, act, { show = null, off = null, stay = false } = {}) {
  const b = el("button", "line", "<b></b><small></small>");
  b.onclick = () => { if (!stay) back(); act(); };
  box.append(b);
  lines.push(() => {
    b.firstChild.textContent = typeof text === "function" ? text() : text;
    b.lastChild.textContent = typeof hint === "function" ? hint() : hint;
    b.hidden = !!show && !show();
    b.disabled = !!off && off();
  });
  return b;
}
const pickText = (id) => { const o = $(id).selectedOptions[0]; return o ? o.text : ""; };
const busyNow = () => !st || !st.ready || !connected || !!st.render || exporting;
const exportBox = sheet("export");
line(exportBox, "Save to this phone", () => pickText("export_fmt") + (!isVideo() ? ", as a download" : $("export_fmt").value.endsWith("-seq") ? ". Downloads as a zip file when the render is done" : ". Downloads when the render is done"), () => doRender("download"), { off: busyNow });
line(exportBox, "Save on the PC", () => { const f = setFolder(isVideo() ? "render" : "export"); return f ? f.shown : "Asks for a folder"; }, () => doRender(), { off: busyNow });
line(exportBox, "Save this frame to the phone", "Only the frame on screen, as one picture", () => saveFrame("download"), { show: isVideo, off: busyNow });
line(exportBox, "File type", () => pickText("export_fmt"), () => pickFrom("File type", choices({ id: "export_fmt" }), $("export_fmt").value, (v) => setField("export_fmt", v)), { stay: true, off: busyNow });
line(exportBox, "Size", () => pickText("out_preset") + (st && st.ready ? ": " + st.out[0] + " × " + st.out[1] : ""), pickSize, { stay: true, off: busyNow });
line(exportBox, "File name", () => (st && st.name_example) || "", async () => {
  const v = await askFor("File name. Tags: {name} {shapes} {mode} {date} {time} {frame}", $("name_pattern").value, "text");
  if (v) setField("name_pattern", v);
}, { stay: true, off: busyNow });
line(exportBox, "Change the PC folder", "Pick where exports on the PC go", () => pickFolder(isVideo() ? "render" : "export", true).then(showFolders));
exportBox.append($("render-link"));

const menuBox = sheet("menu");
const menuName = el("div", "name"); menuBox.append(menuName);
line(menuBox, "Snapshot", "Keep this picture and its settings in a slot, to compare", () => { closeSlot(); snapshot(); }, { off: () => !st || !st.ready });
line(menuBox, () => (keeps() ? "A change acts on: new shapes only" : "A change acts on: the whole picture"),
  () => (keeps() ? "The shapes so far stay. Tap to start the picture again after each change" : "The picture starts again after each change. Tap to keep the shapes so far"),
  () => { localStorage.setItem(KEEP, keeps() ? "0" : "1"); update(); }, { stay: true, show: () => !st || st.kind !== "video" });
line(menuBox, () => (st && st.build_paused ? "Go on building" : "Pause building"), "Playback of the finished frames still works", () => $("pause-build").onclick(), { show: () => !$("pause-build").hidden, off: () => $("pause-build").disabled });
line(menuBox, "Default settings", "All settings back to the start, no painted area, no keyframes", startOver, { off: busyNow });
line(menuBox, "Upload from this phone", "", () => $("pick").onclick(), { off: () => !!(st && st.render) });
line(menuBox, () => (cam.stream ? "Stop the camera" : "Use the camera"), "The camera of this phone as a live picture", () => $("camera").onclick(), { off: () => !!(st && st.render) });
line(menuBox, "Camera frames per second", () => $("cam-fps").value, async () => {
  const v = await askFor("Camera frames per second (1 to 60)", $("cam-fps").value);
  if (v !== null) $("cam-fps").value = Math.max(1, Math.min(60, Math.round(v)));
}, { show: () => !!cam.stream });
line(menuBox, () => (st && st.mask_file ? "Change the mask file" : "Load a mask file"), () => $("mask-file-info").textContent || "A black and white video or picture in place of the painted area", () => openMaskBrowser(), { off: () => $("mask-load").disabled });
line(menuBox, "Swap black and white of the mask", "", () => { $("mask-invert").checked = !$("mask-invert").checked; $("mask-invert").onchange(); rebuild(); }, { show: () => !!(st && st.mask_file) });
line(menuBox, () => $("mask-remove").textContent === "Cancel" ? "Stop loading the mask" : "Remove the mask file", "", () => $("mask-remove").onclick(), { show: () => !!st && !$("mask-remove").hidden });
line(menuBox, "Save the work", "A .primitive file to go on with later", () => $("settings-save").onclick(), { off: busyNow });
line(menuBox, "Load a save or a recipe", "", () => $("settings-load").onclick(), { off: () => !!(st && st.render) });
line(menuBox, "Full screen", "", () => {
  if (document.fullscreenElement) document.exitFullscreen();
  else if (document.documentElement.requestFullscreen) document.documentElement.requestFullscreen().catch(() => note("This browser does not allow full screen."));
});
line(menuBox, "Computer layout", "To come back, open the address again", () => { location.search = "?phone=0"; }, { stay: true });

let toastTimer = 0;
function note(text) {
  toast.textContent = text;
  toast.hidden = false;
  // A sheet covers the picture, so the notice sits on top of it.
  (sheets[layer] || viewEl).append(toast);
  clearTimeout(toastTimer);
  toastTimer = setTimeout(() => { toast.hidden = true; }, 3500);
}
document.addEventListener("pg-note", (e) => note(e.detail));

async function startOver() {
  if (!defaults) return;
  closeSlot();
  const s = readSettings();
  const stays = EXPORT.concat("seq_fps", "build_on", "reuse");
  for (const k of Object.keys(s)) if (k in defaults && !stays.includes(k)) s[k] = defaults[k];
  if (isStill() && Object.keys(st.keys.tracks).length) {
    // A recipe without keyframes takes them away.
    await beforeChange();
    lastEdit = 0;
    send({ t: "recipe", r: { recipe: 1, settings: s } });
    send({ t: "play" });
    return;
  }
  keep(now());
  if (!maskFileOn) { maskData = null; $("mask-invert").checked = false; sendMask(); }
  lastEdit = 0;
  fillSettings(s);
  lastEdit = Date.now();
  send({ t: "settings", s });
  rebuild();
}
async function pickSize() {
  pickFrom("Size", choices({ id: "out_preset" }), $("out_preset").value, async (v) => {
    if (v === "custom") {
      const w = await askFor("Width in pixels", $("out_w").value);
      const h = w === null ? null : await askFor("Height in pixels", $("out_h").value);
      if (h === null) return;
      $("out_w").value = Math.round(w);
      $("out_h").value = Math.round(h);
    }
    setField("out_preset", v);
  });
}

// ---------------------------------------------------------------- layers
// Home, and one layer on top of it: shapes, tools, export, menu or tool.
// Each layer is a step in the browser's history, so the phone's Back button
// goes back to home. In a tool, Back keeps the changes (undo is there).
let layer = null, closing = null, tool = null, item = null, entry = null, beforeUrl = null;
if (history.state && history.state.ph) history.replaceState(null, "");
function go(id, arg) {
  if (closing) return;
  if (layer) { history.replaceState({ ph: id }, ""); leave("keep"); }
  else history.pushState({ ph: id }, "");
  enter(id, arg);
}
function back(how = "keep") {
  if (!layer || closing) return;
  closing = how;
  history.back();
}
window.addEventListener("popstate", () => {
  const how = closing || "keep";
  closing = null;
  if (layer) leave(how);
});
function enter(id, arg) {
  layer = id;
  toast.hidden = true;
  // While a slot is shown the panel holds the slot's settings. A change in
  // any layer would send all of them to the live work.
  closeSlot();
  if (id === "tool") {
    tool = arg;
    entry = now();
    item = itemsOf(tool)[0];
    if (picBlob) { beforeUrl = URL.createObjectURL(picBlob); beforePic.src = beforeUrl; }
    if (tool === PAINT) { document.body.classList.add("ph-painting"); $("mask-erase").checked = false; setMaskOn(true); }
    $("rules-box").open = tool === DIRECTION;   // shows the spot on the picture
    if (tool === DIRECTION && spotOn()) note("Tap the picture to move the spot.");
  } else if (id === "shapes") openStrip();
  if (sheets[id]) sheets[id].hidden = false;
  document.body.dataset.layer = id;
  update();
  drawOverlay();
}
function leave(how) {
  const was = layer;
  // Closed from here on: update() must not go back a second time, which
  // would leave the page.
  layer = null;
  if (was === "tool") {
    flush();
    hideList();
    showBefore(false);
    const painted = tool === PAINT;
    if (painted) { setMaskOn(false); document.body.classList.remove("ph-painting"); }
    $("rules-box").open = false;
    if (st && entry && !sameLook(entry, now())) {
      const before = entry;
      // Not put back (the answer was no): the changes stay, so undo gets them.
      if (how === "cancel") restore(before).then((ok) => { if (!ok) keep(before); });
      else {
        keep(entry);
        if (painted) rebuild();
        else if (isVideo() && st.has_work && tool[0] !== "Video") note("New frames use this. Press the round arrow to use it on every frame.");
      }
    }
    tool = item = entry = null;
    if (beforeUrl) URL.revokeObjectURL(beforeUrl);
    beforeUrl = null;
    beforePic.removeAttribute("src");
  } else if (was === "shapes") stopStrip();
  delete document.body.dataset.layer;
  if (sheets[was]) sheets[was].hidden = true;
  update();
}

function update() {
  const has = !!(st && st.ready);
  // "load_id" changes when a file is loaded, also one with the same name. It
  // stays when a video is read again at another working size.
  const file = st ? st.load_id : histFile;
  if (file !== histFile) {
    histFile = file;
    undos = []; redos = [];
    zoom = { s: 1, x: 0, y: 0 };
    placeZoom();
    if (layer === "tool") { entry = null; back(); }
    if (layer === "shapes") back();
  }
  const rendering = !!(st && st.render), ready = has && connected && !rendering;
  if ((rendering || (st && !has)) && (layer === "tool" || layer === "shapes")) back();
  bOpen.disabled = rendering;
  bUndo.disabled = !undos.length || !ready;
  bRedo.disabled = !redos.length || !ready;
  bPlain.disabled = !has || !connected;
  tabsList.shapes.disabled = tabsList.tools.disabled = !ready;
  tabsList.export.disabled = !has || !connected || exporting;
  for (const [id, b] of Object.entries(tabsList)) b.classList.toggle("on", layer === id);
  playRow.hidden = !has;
  renderRow.hidden = !rendering;
  if (has) {
    const face = st.playing ? "pause" : "play";
    if (bPlay.dataset.face !== face) { bPlay.dataset.face = face; bPlay.innerHTML = I[face]; bPlay.title = st.playing ? "Pause" : "Play"; }
    bPlay.disabled = !ready;
    const turn = camOn() ? "flip" : "again";
    if (bAgain.dataset.face !== turn) {
      bAgain.dataset.face = turn;
      bAgain.innerHTML = I[turn];
      bAgain.title = turn === "flip" ? "Switch between front and back camera" : "Start the picture again";
      bAgain.setAttribute("aria-label", bAgain.title);
    }
    bAgain.disabled = !ready || cam.starting;
    bAgain.classList.toggle("attention", turn === "again" && !!st.needs_restart);
    said.hidden = !$("timeline-row").hidden;
    said.textContent = exporting ? "Exporting…" : "Live camera";
  }
  useSlot.hidden = viewing < 0;
  if (layer === "menu" || layer === "export") for (const f of lines) f();
  if (layer === "menu") menuName.textContent = has ? (st.name ? st.name + "  ·  " : "") + $("info").textContent : "No file open";
  if (layer === "tools") toolTiles.forEach((b, i) => { b.hidden = TOOLS[i][0] === "Video" && !isVideo(); b.classList.toggle("off", !!blocked(TOOLS[i])); });
  if (layer === "shapes") markStrip();
  if (layer === "tool") {
    drawBar();
    bErase.classList.toggle("on", $("mask-erase").checked);
    bInvert.classList.toggle("on", $("mask-invert").checked);
    bClear.disabled = !maskData;
  }
}
document.addEventListener("pg-render", update);

// ------------------------------------------------------------- value bar
// Where a value sits on its range, 0 to 1.
function place(it, v) {
  const p = it.log ? Math.log(Math.max(v, it.lo) / it.lo) / Math.log(it.hi / it.lo) : (v - it.lo) / (it.hi - it.lo);
  return Math.max(0, Math.min(1, p));
}
function drawBar() {
  if (!item || layer !== "tool") return;
  // The setting may have gone, for example Angle after Direction is "Any".
  const all = itemsOf(tool);
  if (!all.includes(item)) item = all[0] || null;
  if (!item) { back(); return; }
  valueBar.querySelector(".n").textContent = item.label;
  valueBar.querySelector(".v").textContent = showVal(item);
  const track = valueBar.querySelector(".track"), fill = track.firstChild;
  const list = !!choices(item);
  track.style.visibility = list ? "hidden" : "";
  if (!list) {
    const a = place(item, Number(defaultOf(item)) || 0), b = place(item, getVal(item));
    fill.style.left = Math.min(a, b) * 100 + "%";
    fill.style.width = Math.abs(a - b) * 100 + "%";
  }
}

function dialog(title) {
  const d = el("dialog", "ph-dialog", "<h3></h3>");
  d.firstChild.textContent = title;
  document.body.append(d);
  d.addEventListener("close", () => d.remove());
  d.addEventListener("click", (e) => { if (e.target === d) d.close(); });
  return d;
}
// Asks for a number (also past the range of the drag) or a text. Null = cancelled.
function askFor(title, start, type = "number") {
  return new Promise((done) => {
    const d = dialog(title);
    const f = el("form", "", '<div class="num"><input></div><div class="ask-buttons"><button type="button">Cancel</button><button class="primary">OK</button></div>');
    f.method = "dialog";
    const inp = f.querySelector("input");
    inp.type = type;
    if (type === "number") { inp.step = "any"; inp.inputMode = "decimal"; }
    inp.value = start;
    let out = null;
    f.querySelector("button").onclick = () => d.close();
    f.onsubmit = () => {
      const v = inp.value.trim();
      if (type === "text") out = v || null;
      else if (v !== "" && Number.isFinite(Number(v))) out = Number(v);
    };
    d.addEventListener("close", () => done(out));
    d.append(f);
    d.showModal();
    inp.focus();
    inp.select();
  });
}
function pickFrom(title, list, current, act) {
  const d = dialog(title);
  for (const [v, text] of list) {
    const b = el("button", "opt" + (v === current ? " on" : ""));
    b.textContent = text;
    b.onclick = () => { d.close(); act(v); };
    d.append(b);
  }
  d.showModal();
  return d;
}
async function typeValue(it) {
  const list = choices(it);
  if (list) {
    const d = pickFrom(it.label, list, getVal(it), (v) => { setVal(it, v); flush(); });
    if (it.id === "background") {
      const c = el("input");
      c.type = "color";
      c.value = $("background-pick").value;
      c.onchange = () => { d.close(); setVal(it, c.value.replace("#", "")); flush(); };
      d.append(el("div", "", "Any color:"), c);
    }
    return;
  }
  const v = await askFor(it.label, Number(getVal(it).toFixed(3)));
  if (v === null || layer !== "tool") return;
  setVal(it, !it.exact && Number.isInteger(it.step || 1) ? Math.round(v) : v);
  flush();
}

// ------------------------------------------------------ list of settings
const ROW = 46;
let listOn = false;
function showList(tap) {
  const rows = listBox.querySelector(".rows");
  rows.textContent = "";
  listBox.classList.toggle("tap", tap);
  for (const it of itemsOf(tool)) {
    const r = el("button", "", "<span></span><span></span>");
    r.firstChild.textContent = it.label;
    r.lastChild.textContent = showVal(it);
    r.onclick = () => { item = it; hideList(); drawBar(); };
    rows.append(r);
  }
  listBox.hidden = false;
  listOn = true;
  moveList(itemsOf(tool).indexOf(item));
}
function hideList() { listBox.hidden = true; listOn = false; }
// The chosen row sits in the middle; the list moves with the finger.
function moveList(pos) {
  const rows = listBox.querySelector(".rows"), n = rows.children.length;
  pos = Math.max(0, Math.min(n - 1, pos));
  rows.style.transform = listBox.classList.contains("tap") ? "" : "translateY(" + -(pos + 0.5) * ROW + "px)";
  [...rows.children].forEach((r, i) => r.classList.toggle("on", i === Math.round(pos)));
  return Math.round(pos);
}

// ------------------------------------------------------- hold to compare
function holdButton(b, act) {
  b.addEventListener("pointerdown", (e) => { if (b.disabled) return; b.setPointerCapture(e.pointerId); act(true); });
  for (const t of ["pointerup", "pointercancel", "lostpointercapture"]) b.addEventListener(t, () => act(false));
}
function showBefore(on) { beforePic.hidden = !on || !beforeUrl; }
holdButton(bPlain, showOriginal);
holdButton(bBefore, showBefore);
document.addEventListener("contextmenu", (e) => { if (!e.target.closest("input, .slot")) e.preventDefault(); });

// ------------------------------------------------------------------ zoom
// s: how many times larger; x, y: how far the middle of the picture moved.
let zoom = { s: 1, x: 0, y: 0 };
const ZOOM_MAX = 8;
function placeZoom() {
  const pic = $("picture");
  if (zoom.s <= 1.001) zoom = { s: 1, x: 0, y: 0 };
  const mx = Math.max(0, (pic.offsetWidth * zoom.s - viewEl.clientWidth) / 2), my = Math.max(0, (pic.offsetHeight * zoom.s - viewEl.clientHeight) / 2);
  zoom.x = Math.max(-mx, Math.min(mx, zoom.x));
  zoom.y = Math.max(-my, Math.min(my, zoom.y));
  const t = zoom.s === 1 ? "" : "translate(" + zoom.x + "px," + zoom.y + "px) scale(" + zoom.s + ")";
  for (const e of [pic, $("original"), $("slot-view"), beforePic]) e.style.transform = t;
  placeOverlay();
}
function toggleZoom(cx, cy) {
  if (zoom.s > 1) zoom = { s: 1, x: 0, y: 0 };
  else {
    const r = viewEl.getBoundingClientRect(), s = 3;
    zoom = { s, x: -(cx - r.left - r.width / 2) * (s - 1), y: -(cy - r.top - r.height / 2) * (s - 1) };
  }
  placeZoom();
}
new ResizeObserver(() => { if (zoom.s > 1) placeZoom(); }).observe(viewEl);

// --------------------------------------------------------------- fingers
// One finger in a tool: the first few pixels decide between left-right (the
// value) and up-down (the list) for the whole drag. In "Paint area" one
// finger paints (app.js does that). One finger at home: hold for the original
// picture, or move the zoomed picture. Two fingers: zoom and move, everywhere.
const DECIDE = 8;
const fingers = new Map();
let g = null;                // the gesture going on
let lastTap = 0;
const middle = () => {
  const [a, b] = [...fingers.values()], r = viewEl.getBoundingClientRect();
  return { x: (a.x + b.x) / 2 - r.left - r.width / 2, y: (a.y + b.y) / 2 - r.top - r.height / 2, d: Math.max(10, Math.hypot(a.x - b.x, a.y - b.y)) };
};
function endHold() { if (g && g.timer) clearTimeout(g.timer); if (g && g.kind === "hold") showOriginal(false); }
const spotOn = () => ["toward", "around"].includes(fieldValue("c_angle"));
function putSpot(e) {
  const r = overlay.getBoundingClientRect(), x = (e.clientX - r.left) / r.width, y = (e.clientY - r.top) / r.height;
  if (x < 0 || x > 1 || y < 0 || y > 1) return;
  if (keyedElsewhere("c_x") || keyedElsewhere("c_y")) { note(keyedText("The spot")); return; }
  const keyed = keyState("c_x") || keyState("c_y");
  setField("c_x", Math.round(x * 1000) / 10);
  setField("c_y", Math.round(y * 1000) / 10);
  if (keyed) keyChanged(); else rebuild();
}

// In the capture phase, so a second finger is seen before the brush gets it.
viewEl.addEventListener("pointerdown", (e) => {
  if (e.target.closest("button, .slot, #error, #drop-hint")) return;
  if (!st || !st.ready || (e.pointerType === "mouse" && e.button !== 0)) return;
  if (listOn && listBox.classList.contains("tap")) { hideList(); e.stopPropagation(); return; }
  fingers.set(e.pointerId, { x: e.clientX, y: e.clientY });
  const painting = layer === "tool" && tool === PAINT;
  if (fingers.size >= 2) {
    e.stopPropagation();
    if (fingers.size > 2) return;
    viewEl.setPointerCapture(e.pointerId);
    endHold();
    flush();
    if (g && g.kind === "list") hideList();
    // The first finger may have left a dab of paint: take it away.
    if (g && g.kind === "paint") { maskDrawing = false; maskData = g.mask; sendMask(); drawOverlay(); }
    g = { kind: "pinch", from: middle(), zoom: { ...zoom } };
    return;
  }
  if (painting) { g = { kind: "paint", mask: copyCanvas(maskData) }; return; }
  viewEl.setPointerCapture(e.pointerId);
  g = { kind: "new", x: e.clientX, y: e.clientY, zoom: { ...zoom }, timer: 0 };
  if (layer !== "tool" && viewing < 0) g.timer = setTimeout(() => { g.kind = "hold"; showOriginal(true); }, 350);
}, true);

function startValue() {
  if (st.render) return;
  g.kind = "value"; g.it = item; g.v = getVal(item);
}
viewEl.addEventListener("pointermove", (e) => {
  if (!fingers.has(e.pointerId) || !g) return;
  fingers.set(e.pointerId, { x: e.clientX, y: e.clientY });
  if (g.kind === "pinch") {
    if (fingers.size !== 2) return;
    const m = middle(), s = Math.max(1, Math.min(ZOOM_MAX, g.zoom.s * m.d / g.from.d)), k = s / g.zoom.s;
    zoom = { s, x: m.x - (g.from.x - g.zoom.x) * k, y: m.y - (g.from.y - g.zoom.y) * k };
    placeZoom();
    return;
  }
  const dx = e.clientX - g.x, dy = e.clientY - g.y;
  if (g.kind === "new") {
    if (Math.hypot(dx, dy) < DECIDE) return;
    clearTimeout(g.timer);
    // Count from here, so the value does not jump by the first few pixels.
    g.x = e.clientX; g.y = e.clientY;
    if (layer !== "tool") g.kind = "pan";
    else if (Math.abs(dx) >= Math.abs(dy)) startValue();
    else { g.kind = "list"; showList(false); g.row = itemsOf(tool).indexOf(item); g.at = g.row; }
    return;
  }
  if (g.kind === "value") setVal(g.it, dragged(g.it, g.v, dx));
  else if (g.kind === "list") g.at = moveList(g.row - dy / ROW);
  else if (g.kind === "pan") { zoom.x = g.zoom.x + dx; zoom.y = g.zoom.y + dy; placeZoom(); }
}, true);

function fingerUp(e) {
  if (!fingers.delete(e.pointerId) || !g) return;
  if (g.kind === "pinch") { if (!fingers.size) g = null; return; }
  endHold();
  if (g.kind === "value") flush();
  else if (g.kind === "list") {
    const it = itemsOf(tool)[g.at];
    hideList();
    if (it && e.type === "pointerup") item = it;
    drawBar();
  } else if (g.kind === "paint") setTimeout(update, 0);
  else if (g.kind === "new" && e.type === "pointerup") {
    if (viewing >= 0) closeSlot(), update();
    else if (layer === "tool" && tool === DIRECTION && spotOn()) putSpot(e);
    else if (Date.now() - lastTap < 300) { toggleZoom(e.clientX, e.clientY); lastTap = 0; }   // double tap
    else lastTap = Date.now();
  }
  g = null;
}
viewEl.addEventListener("pointerup", fingerUp, true);
viewEl.addEventListener("pointercancel", fingerUp, true);

// The value after a drag of dx pixels from value v.
function dragged(it, v, dx) {
  const w = viewEl.clientWidth, list = choices(it);
  if (list) {
    const at = Math.max(0, list.findIndex(([x]) => x === v));
    return list[Math.max(0, Math.min(list.length - 1, at + Math.round(dx / Math.min(80, w / list.length))))][0];
  }
  let x, size = it.step || 1;
  if (it.log) {
    x = Math.exp(Math.log(Math.max(v, it.lo)) + (dx / w) * Math.log(it.hi / it.lo) * 0.6);
    size = x < 100 ? 1 : x < 1000 ? 10 : 50;
  } else x = v + (dx / w) * (it.hi - it.lo);
  x = Math.abs(dx) < 2 ? v : Math.round(x / size) * size;
  return Number(Math.max(Math.min(it.lo, v), Math.min(Math.max(it.hi, v), x)).toFixed(4));
}

// The bar at the top: a tap types a value, a drag changes it. While painting
// this is the only place to drag, because the picture takes the paint.
let barDrag = null;
valueBar.addEventListener("pointerdown", (e) => { if (item) { valueBar.setPointerCapture(e.pointerId); barDrag = { x: e.clientX, v: getVal(item), it: item, moved: false }; } });
valueBar.addEventListener("pointermove", (e) => {
  if (!barDrag) return;
  const dx = e.clientX - barDrag.x;
  if (!barDrag.moved && Math.abs(dx) < DECIDE) return;
  if (!barDrag.moved) { barDrag.moved = true; barDrag.x = e.clientX; return; }
  setVal(barDrag.it, dragged(barDrag.it, barDrag.v, dx));
});
valueBar.addEventListener("pointercancel", () => { barDrag = null; flush(); });
valueBar.addEventListener("pointerup", () => { if (barDrag && barDrag.moved) flush(); });
valueBar.onclick = () => { const moved = barDrag && barDrag.moved; barDrag = null; if (!moved && item) typeValue(item); };

// ----------------------------------------------------------- shape kinds
// Small pictures of the open file in each kind of shape, made by /try one
// after the other. They are kept until a setting that they show changes.
let stripJob = null;
const pics = { key: null, urls: [] };
function stripKey() {
  const s = readSettings();
  const shows = ["alpha", "background", "metric", "c_angle", "c_angle_deg", "c_angle_step", "c_x", "c_y", "c_min_size", "c_max_size", "c_shrink", "c_min_ratio", "c_max_ratio", "c_grid", "chains", "random", "age", "k"];
  return JSON.stringify([st.name, st.original, st.video ? st.video.view : 0, Math.min(80, s.count), shows.map((k) => s[k])]);
}
function openStrip() {
  stopStrip();
  const cells = strip.querySelector(".cells"), key = stripKey();
  if (pics.key !== key) { pics.urls.forEach((u) => u && URL.revokeObjectURL(u)); pics.urls = []; pics.key = key; }
  cells.textContent = "";
  choices({ id: "mode" }).forEach(([v, text], i) => {
    const b = el("button", "cell", "<span class=pic></span><span class=t></span>");
    b.dataset.mode = v;
    b.lastChild.textContent = text;
    if (pics.urls[i]) addPic(b, pics.urls[i]);
    b.onclick = () => pickMode(v);
    cells.append(b);
  });
  markStrip();
  // Laid out first, so the kind in use can be scrolled to the middle.
  requestAnimationFrame(() => { const on = cells.querySelector(".on"); if (on) cells.scrollLeft = on.offsetLeft - (cells.clientWidth - on.offsetWidth) / 2; });
  fillStrip(cells);
}
function addPic(b, url) { const img = el("img"); img.alt = ""; img.src = url; b.firstChild.replaceChildren(img); }
async function fillStrip(cells) {
  const job = stripJob = new AbortController();
  // All pictures from the frame that was on screen when the strip opened.
  const frame = st.video ? "&frame=" + st.video.view : "";
  for (let i = 0; i < cells.children.length; i++) {
    if (pics.urls[i]) continue;
    try {
      const r = await fetch("/try?mode=" + cells.children[i].dataset.mode + frame, { signal: job.signal });
      if (!r.ok) continue;
      const url = URL.createObjectURL(await r.blob());
      if (job.signal.aborted) { URL.revokeObjectURL(url); return; }
      pics.urls[i] = url;
      addPic(cells.children[i], url);
    } catch (e) { return; }   // the strip was closed
  }
}
function stopStrip() { if (stripJob) stripJob.abort(); stripJob = null; }
function markStrip() { const v = fieldValue("mode"); for (const b of strip.querySelectorAll(".cell")) b.classList.toggle("on", b.dataset.mode === v); }
function pickMode(v) {
  if (v === fieldValue("mode")) return;
  if (keyedElsewhere("mode")) { note(keyedText("The kind of shape")); return; }
  const keyed = keyState("mode");
  if (!keyed) keep(now());
  setField("mode", v);
  markStrip();
  if (keyed) keyChanged(); else rebuild();
}

// For a test script.
window.phonePage = { get layer() { return layer; }, get item() { return item && item.id; }, get zoom() { return zoom; }, get undos() { return undos.length; }, get pics() { return pics.urls.filter(Boolean).length; } };

update();
})();
