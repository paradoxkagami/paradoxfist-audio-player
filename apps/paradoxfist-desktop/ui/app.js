const invoke = window.__TAURI__.core.invoke;

const EQ_LABELS = ["31", "62", "125", "250", "500", "1k", "2k", "4k", "8k", "16k"];
const EQ_PRESETS = {
  flat:   [0, 0, 0, 0, 0, 0, 0, 0, 0, 0],
  heavy:  [5, 4, 2, 0, -1, 0, 2, 3, 4, 3],
  pop:    [-1, 1, 3, 4, 2, 0, -1, 1, 2, 3],
  jazz:   [3, 2, 1, 2, -1, -1, 0, 2, 3, 2],
  vocal:  [-2, -1, 0, 2, 4, 4, 3, 1, 0, -1],
  bright: [0, 0, 0, 0, 1, 2, 3, 4, 5, 5],
};

let allTracks = [];
let filteredTracks = [];
let currentFilter = "all";
let currentTrackPath = null;
let lastEndedSeq = 0;
let isSeeking = false;
let shuffleOn = false;
let repeatOn = true;
let devicesCache = [];

const VINYL_INTENSITY_LABEL = {
  Reference: "参考",
  Warm: "温润",
  Classic: "浓郁",
};

let dspState = {
  direct_source: false,
  hf_restore: {
    enabled: false,
    strength: "Standard",
    auto_lossy_only: true,
    upsample_2x: false,
  },
  vinyl_enabled: false,
  vinyl_mode: "Standard",
  vinyl_intensity: "Warm",
  eq: {
    enabled: false,
    gains_db: [0, 0, 0, 0, 0, 0, 0, 0, 0, 0],
    auto_preamp: true,
  },
  volume: 1.0,
};

let tubeState = {
  enabled: false,
  input_gain_db: 0.0,
  output_gain_db: 0.0,
  loudness_normalize: true,
  slim: 1.0,
  wet: 1.0,
};

let latestTubeStatus = null;

let latestSnapshot = null;
let cassetteAngle = 0;
let lastCoverRev = 0;
let currentCoverUri = null;
let selectedCassetteOverride = "auto";

// 6 original high-craft multi-material procedural cassette deck themes
const CASSETTE_THEMES = {
  ceramic_iv: {
    label: "CERAMIC IV",
    subtitle: "TYPE IV · CERAMIC COMPOSITE",
    seriesTag: "DSD REFERENCE",
    shellGrad: ["#e6e1d5", "#d4cec0", "#c2baa8"],
    shellBorder: "#a7997c",
    bevelLight: "rgba(255, 252, 244, 0.72)",
    bevelDark: "rgba(60, 52, 38, 0.35)",
    translucent: false,
    brushAlpha: 0.04,
    labelBg: "#f2efe6",
    labelBorder: "rgba(150, 130, 88, 0.45)",
    headerGrad: ["#c8a03c", "#96711d"],
    headerText: "#12100a",
    titleText: "#231e14",
    artistText: "#63563f",
    lineColor: "rgba(130, 114, 86, 0.25)",
    windowFrame: "#2b2720",
    windowBg: "#0d0c0b",
    hubOuter: "#d8b454",
    hubInner: "#1b1812",
    hubSpoke: "#f7e3a1",
    tapeColor: "#2c2218",
    tapeSheen: "rgba(218, 178, 92, 0.22)",
    trapGrad: ["#cfc8b8", "#b9b09e"],
    screwFill: "#3a352c",
    screwRim: "#8d826c",
    accent: "#b88f28",
  },
  obsidian_metal: {
    label: "OBSIDIAN METAL",
    subtitle: "TYPE IV · ANODIZED ALLOY",
    seriesTag: "176K+ MASTER",
    shellGrad: ["#2c2d36", "#181920", "#101116"],
    shellBorder: "#d4af37",
    bevelLight: "rgba(242, 213, 126, 0.26)",
    bevelDark: "rgba(0, 0, 0, 0.75)",
    translucent: false,
    brushAlpha: 0.07,
    labelBg: "#121319",
    labelBorder: "rgba(212, 175, 55, 0.52)",
    headerGrad: ["#e4c057", "#a57d1d"],
    headerText: "#0b0b0e",
    titleText: "#f6df95",
    artistText: "#a4a6b5",
    lineColor: "rgba(212, 175, 55, 0.16)",
    windowFrame: "#24211b",
    windowBg: "#07070a",
    hubOuter: "#d4af37",
    hubInner: "#121217",
    hubSpoke: "#f8e29c",
    tapeColor: "#241d15",
    tapeSheen: "rgba(212, 175, 55, 0.24)",
    trapGrad: ["#20212a", "#121319"],
    screwFill: "#2a2b34",
    screwRim: "#6c6347",
    accent: "#f2d57e",
  },
  smoked_chrome: {
    label: "SMOKED CHROME",
    subtitle: "TYPE II · HIGH BIAS 70µs",
    seriesTag: "88K+ STUDIO",
    shellGrad: ["#2a2c34", "#1b1d24", "#14161c"],
    shellBorder: "#686e82",
    bevelLight: "rgba(210, 220, 245, 0.20)",
    bevelDark: "rgba(0, 0, 0, 0.72)",
    translucent: true,
    ribColor: "rgba(180, 195, 225, 0.08)",
    brushAlpha: 0.02,
    labelBg: "#eceef2",
    labelBorder: "rgba(160, 168, 185, 0.55)",
    headerGrad: ["#9b252e", "#6d151c"],
    headerText: "#f7f5f2",
    titleText: "#1a1d24",
    artistText: "#5a606e",
    lineColor: "rgba(90, 96, 110, 0.22)",
    windowFrame: "#1f222a",
    windowBg: "#08090c",
    hubOuter: "#d6dbe5",
    hubInner: "#1a1c22",
    hubSpoke: "#ffffff",
    tapeColor: "#231e1a",
    tapeSheen: "rgba(180, 196, 224, 0.22)",
    trapGrad: ["#24262f", "#16181f"],
    screwFill: "#323540",
    screwRim: "#7d8499",
    accent: "#d14954",
  },
  titanium_studio: {
    label: "TITANIUM STUDIO",
    subtitle: "TYPE II · PRECISION 24-BIT",
    seriesTag: "STUDIO PRO",
    shellGrad: ["#a9b0ba", "#88919e", "#6c7482"],
    shellBorder: "#c8cfd9",
    bevelLight: "rgba(255, 255, 255, 0.45)",
    bevelDark: "rgba(20, 26, 36, 0.45)",
    translucent: false,
    brushAlpha: 0.09,
    labelBg: "#f5f7fa",
    labelBorder: "rgba(60, 90, 145, 0.45)",
    headerGrad: ["#275494", "#183766"],
    headerText: "#eef4ff",
    titleText: "#141d2e",
    artistText: "#4b5a73",
    lineColor: "rgba(65, 92, 138, 0.22)",
    windowFrame: "#2b323e",
    windowBg: "#090b10",
    hubOuter: "#e0e5ec",
    hubInner: "#1d222b",
    hubSpoke: "#ffffff",
    tapeColor: "#241d17",
    tapeSheen: "rgba(145, 185, 240, 0.22)",
    trapGrad: ["#8c95a3", "#6d7583"],
    screwFill: "#49515e",
    screwRim: "#b8c0cc",
    accent: "#3c78cf",
  },
  amber_master: {
    label: "AMBER MASTER",
    subtitle: "TYPE I · LOSSLESS ARCHIVE",
    seriesTag: "LOSSLESS PCM",
    shellGrad: ["#4a2c12", "#2d1908", "#1d1005"],
    shellBorder: "#c47d34",
    bevelLight: "rgba(255, 198, 125, 0.28)",
    bevelDark: "rgba(10, 4, 0, 0.78)",
    translucent: true,
    ribColor: "rgba(240, 165, 80, 0.11)",
    brushAlpha: 0.02,
    labelBg: "#f4ead9",
    labelBorder: "rgba(186, 120, 48, 0.55)",
    headerGrad: ["#c46d24", "#8a4411"],
    headerText: "#fff7ec",
    titleText: "#2c1a0a",
    artistText: "#725030",
    lineColor: "rgba(155, 102, 48, 0.24)",
    windowFrame: "#2e1a09",
    windowBg: "#0b0704",
    hubOuter: "#e0a55a",
    hubInner: "#211307",
    hubSpoke: "#ffe2b3",
    tapeColor: "#332010",
    tapeSheen: "rgba(240, 175, 92, 0.26)",
    trapGrad: ["#3d230e", "#221206"],
    screwFill: "#3d2612",
    screwRim: "#a66d35",
    accent: "#e59642",
  },
  carbon_classic: {
    label: "CARBON CLASSIC",
    subtitle: "TYPE I · NORMAL POSITION",
    seriesTag: "STANDARD PCM",
    shellGrad: ["#25272d", "#191b20", "#111216"],
    shellBorder: "#525663",
    bevelLight: "rgba(255, 255, 255, 0.14)",
    bevelDark: "rgba(0, 0, 0, 0.75)",
    translucent: false,
    brushAlpha: 0.05,
    labelBg: "#ebe6da",
    labelBorder: "rgba(120, 114, 100, 0.48)",
    headerGrad: ["#3a3f4d", "#262933"],
    headerText: "#f2efe6",
    titleText: "#1c1d22",
    artistText: "#5f626e",
    lineColor: "rgba(95, 98, 110, 0.22)",
    windowFrame: "#202228",
    windowBg: "#08090c",
    hubOuter: "#c4c7d1",
    hubInner: "#181a20",
    hubSpoke: "#f4f5f8",
    tapeColor: "#261f18",
    tapeSheen: "rgba(200, 204, 218, 0.18)",
    trapGrad: ["#202228", "#14161b"],
    screwFill: "#2f323b",
    screwRim: "#6c7180",
    accent: "#a5aab8",
  },
};

const CASSETTE_KEYS = [
  "auto",
  "ceramic_iv",
  "obsidian_metal",
  "smoked_chrome",
  "titanium_studio",
  "amber_master",
  "carbon_classic",
];

function pickCassetteThemeKey(track) {
  if (selectedCassetteOverride !== "auto") return selectedCassetteOverride;
  if (!track) return "ceramic_iv";
  if (track.is_dsd) return "ceramic_iv";
  if (track.sample_rate >= 176400) return "obsidian_metal";
  if (track.sample_rate >= 88200) return "smoked_chrome";
  if (track.bits_per_sample >= 24) return "titanium_studio";
  if (["FLAC", "WAV", "ALAC", "AIFF"].includes(track.codec)) return "amber_master";
  return "carbon_classic";
}

function initCassettePicker() {
  const picker = document.getElementById("cassette-picker");
  picker.textContent = "";
  CASSETTE_KEYS.forEach((key) => {
    const btn = document.createElement("button");
    btn.className = "cassette-chip" + (key === selectedCassetteOverride ? " active" : "");
    btn.textContent = key === "auto" ? "自动 (按音质)" : CASSETTE_THEMES[key].label;
    btn.addEventListener("click", () => {
      selectedCassetteOverride = key;
      picker.querySelectorAll(".cassette-chip").forEach((b) => b.classList.remove("active"));
      btn.classList.add("active");
    });
    picker.appendChild(btn);
  });
}

function fmtTime(ms) {
  const sec = Math.max(0, Math.floor((ms || 0) / 1000));
  const m = Math.floor(sec / 60);
  const s = sec % 60;
  return `${String(m).padStart(2, "0")}:${String(s).padStart(2, "0")}`;
}

function fmtSpec(track) {
  if (!track) return "";
  if (track.is_dsd) {
    const mhz = (track.sample_rate / 1_000_000).toFixed(2);
    return `${track.codec} · DSD ${mhz} MHz · 1-bit · ${track.channels}ch`;
  }
  const khz = (track.sample_rate / 1000).toFixed(track.sample_rate % 1000 === 0 ? 0 : 1);
  return `${track.codec} · ${khz} kHz · ${track.bits_per_sample}-bit · ${track.channels}ch`;
}

// Build 10-band EQ sliders
function initEqSliders() {
  const wrap = document.getElementById("eq-sliders");
  wrap.textContent = "";
  EQ_LABELS.forEach((label, idx) => {
    const col = document.createElement("div");
    col.className = "eq-col";

    const valSpan = document.createElement("span");
    valSpan.className = "eq-val";
    valSpan.id = `eq-val-${idx}`;
    valSpan.textContent = "0.0";

    const input = document.createElement("input");
    input.type = "range";
    input.min = "-10";
    input.max = "10";
    input.step = "0.5";
    input.value = "0";
    input.dataset.band = String(idx);
    input.addEventListener("input", () => {
      const val = parseFloat(input.value);
      dspState.eq.gains_db[idx] = val;
      valSpan.textContent = (val > 0 ? "+" : "") + val.toFixed(1);
      pushDspSettings();
    });

    const freqSpan = document.createElement("span");
    freqSpan.className = "eq-freq";
    freqSpan.textContent = label;

    col.appendChild(valSpan);
    col.appendChild(input);
    col.appendChild(freqSpan);
    wrap.appendChild(col);
  });
}

function syncEqSlidersUI() {
  dspState.eq.gains_db.forEach((val, idx) => {
    const input = document.querySelector(`#eq-sliders input[data-band="${idx}"]`);
    if (input) input.value = String(val);
    const lbl = document.getElementById(`eq-val-${idx}`);
    if (lbl) lbl.textContent = (val > 0 ? "+" : "") + val.toFixed(1);
  });
}

async function pushDspSettings() {
  try {
    await invoke("set_dsp_settings", { settings: dspState });
    syncDspControlsUI();
  } catch (e) {
    console.error(e);
  }
}

async function pushTubeSettings() {
  try {
    await invoke("set_tube_settings", { settings: tubeState });
    syncTubeControlsUI();
  } catch (e) {
    console.error("set_tube_settings failed:", e);
  }
}

function fmtSignedDb(v) {
  const n = Number(v) || 0;
  return `${n >= 0 ? "+" : ""}${n.toFixed(1)} dB`;
}

function syncTubeControlsUI() {
  document.getElementById("chk-tube").checked = tubeState.enabled;
  document.getElementById("chk-tube-norm").checked = tubeState.loudness_normalize;
  document.getElementById("rng-tube-in").value = String(tubeState.input_gain_db);
  document.getElementById("rng-tube-out").value = String(tubeState.output_gain_db);
  document.getElementById("rng-tube-wet").value = String(Math.round(tubeState.wet * 100));
  document.getElementById("rng-tube-slim").value = String(tubeState.slim);

  document.getElementById("val-tube-in").textContent = fmtSignedDb(tubeState.input_gain_db);
  document.getElementById("val-tube-out").textContent = fmtSignedDb(tubeState.output_gain_db);
  document.getElementById("val-tube-wet").textContent = `${Math.round(tubeState.wet * 100)}%`;
  document.getElementById("val-tube-slim").textContent = Number(tubeState.slim).toFixed(2);

  const qTube = document.getElementById("quick-tube");
  const model = latestTubeStatus && latestTubeStatus.active_model;
  const active = tubeState.enabled && !dspState.direct_source && Boolean(model);
  qTube.classList.toggle("on", active);
  if (active) {
    qTube.textContent = `胆机 · ${model.display_name}`;
  } else if (tubeState.enabled && !model) {
    qTube.textContent = "胆机 (未加载模型)";
  } else {
    qTube.textContent = "胆机 NAM OFF";
  }

  const dot = document.getElementById("tube-dot");
  const txt = document.getElementById("tube-status-text");
  if (latestTubeStatus) {
    dot.className = "tube-dot";
    if (latestTubeStatus.state === "ready") dot.classList.add("ready");
    else if (latestTubeStatus.state === "loading") dot.classList.add("loading");
    else if (latestTubeStatus.state === "error") dot.classList.add("error");
    else if (
      latestTubeStatus.state === "bypass_rate" ||
      latestTubeStatus.state === "bypass_direct"
    ) {
      dot.classList.add("bypass");
    }
    txt.textContent = latestTubeStatus.message || "未加载 .nam 模型";
  }
}

async function refreshTubeModels() {
  try {
    const models = await invoke("list_tube_models");
    const sel = document.getElementById("sel-tube-model");
    const prev = sel.value;
    sel.textContent = "";
    const defOpt = document.createElement("option");
    defOpt.value = "";
    defOpt.textContent =
      models.length > 0
        ? "（请选择 models/ 目录中的 .nam 模型）"
        : "（models/ 目录为空，可点击右侧导入 .nam）";
    sel.appendChild(defOpt);
    models.forEach((m) => {
      const opt = document.createElement("option");
      opt.value = m.id;
      const kb = (m.size_bytes / 1024).toFixed(0);
      opt.textContent = `${m.file_name} (${kb} KB)`;
      sel.appendChild(opt);
    });
    if (prev && models.some((m) => m.id === prev)) {
      sel.value = prev;
    }
  } catch (e) {
    console.error("list_tube_models failed:", e);
  }
}

function syncDspControlsUI() {
  document.getElementById("chk-direct").checked = dspState.direct_source;
  document.getElementById("chk-hf").checked = dspState.hf_restore.enabled;
  document.getElementById("chk-hf-auto-lossy").checked = dspState.hf_restore.auto_lossy_only;
  document.getElementById("chk-hf-upsample").checked = Boolean(dspState.hf_restore.upsample_2x);
  document.getElementById("chk-vinyl").checked = dspState.vinyl_enabled;
  document.getElementById("chk-eq").checked = dspState.eq.enabled;
  document.getElementById("chk-auto-preamp").checked = dspState.eq.auto_preamp;

  document.querySelectorAll("#hf-modes .mode-card").forEach((btn) => {
    btn.classList.toggle("active", btn.dataset.strength === dspState.hf_restore.strength);
  });

  document.querySelectorAll("#vinyl-modes .mode-card").forEach((btn) => {
    btn.classList.toggle("active", btn.dataset.mode === dspState.vinyl_mode);
  });

  document.querySelectorAll("#vinyl-intensity .intensity-btn").forEach((btn) => {
    btn.classList.toggle("active", btn.dataset.intensity === dspState.vinyl_intensity);
  });

  const qDirect = document.getElementById("quick-direct");
  qDirect.classList.toggle("on", dspState.direct_source);
  qDirect.textContent = dspState.direct_source ? "源码直通 ON" : "源码直通 OFF";

  const qHf = document.getElementById("quick-hf");
  const hfActive = dspState.hf_restore.enabled && !dspState.direct_source;
  qHf.classList.toggle("on", hfActive);
  const upTag = dspState.hf_restore.upsample_2x ? " 2×" : "";
  qHf.textContent = hfActive ? `高频修复 · ${dspState.hf_restore.strength}${upTag}` : "高频修复 OFF";

  const qVinyl = document.getElementById("quick-vinyl");
  const vinylActive = dspState.vinyl_enabled && !dspState.direct_source;
  qVinyl.classList.toggle("on", vinylActive);
  const intLbl = VINYL_INTENSITY_LABEL[dspState.vinyl_intensity] || dspState.vinyl_intensity;
  qVinyl.textContent = vinylActive
    ? `黑胶 · ${dspState.vinyl_mode} (${intLbl})`
    : "黑胶引擎 OFF";

  const qEq = document.getElementById("quick-eq");
  const eqActive = dspState.eq.enabled && !dspState.direct_source;
  qEq.classList.toggle("on", eqActive);
  qEq.textContent = eqActive ? "10段 EQ ON" : "10段 EQ OFF";

  const volSlider = document.getElementById("vol-slider");
  volSlider.disabled = dspState.direct_source;
  syncTubeControlsUI();
}

async function loadDevices() {
  try {
    devicesCache = await invoke("list_devices");
    renderDeviceSelect();
  } catch (e) {
    console.error("list_devices failed:", e);
  }
}

function renderDeviceSelect(selectedId) {
  const backend = document.getElementById("sel-backend").value;
  const sel = document.getElementById("sel-device");
  const wantAsio = backend === "Asio";
  const matching = devicesCache.filter((d) =>
    wantAsio ? d.backend === "Asio" : d.backend !== "Asio"
  );
  sel.textContent = "";
  if (matching.length === 0) {
    const opt = document.createElement("option");
    opt.value = "";
    opt.textContent = wantAsio ? "未检测到 64 位 ASIO 驱动" : "系统默认音频设备";
    sel.appendChild(opt);
    return;
  }
  matching.forEach((d) => {
    const opt = document.createElement("option");
    opt.value = d.id;
    opt.textContent = d.name + (d.is_default ? " [默认]" : "");
    sel.appendChild(opt);
  });
  if (selectedId && matching.some((d) => d.id === selectedId)) {
    sel.value = selectedId;
  } else {
    const usbDac = matching.find((d) => d.name.toUpperCase().includes("USB DAC"));
    if (usbDac) sel.value = usbDac.id;
  }
}

async function applyOutputConfig() {
  const backend = document.getElementById("sel-backend").value;
  const selDev = document.getElementById("sel-device");
  const deviceId = selDev.value || null;
  const deviceName = selDev.options[selDev.selectedIndex]?.textContent || "Default";
  const dsdMode = document.getElementById("sel-dsd-mode").value;
  await invoke("set_output_config", {
    config: {
      backend,
      device_id: deviceId,
      device_name: deviceName,
      dsd_mode: dsdMode,
    },
  });
  // Seamlessly apply new output device/mode while preserving both position AND Paused state
  if (currentTrackPath && latestSnapshot && (latestSnapshot.state === "Playing" || latestSnapshot.state === "Paused")) {
    const resumeMs = latestSnapshot.position_ms || 0;
    const startPaused = latestSnapshot.state === "Paused";
    await invoke("play_track", { path: currentTrackPath, startMs: resumeMs, startPaused });
  }
}

async function loadTracks() {
  const filterArg = currentFilter === "all" ? null : currentFilter;
  allTracks = await invoke("get_tracks", { filter: filterArg });
  renderTrackList();
}

function renderTrackList() {
  const query = document.getElementById("search-input").value.trim().toLowerCase();
  filteredTracks = allTracks.filter((t) => {
    if (!query) return true;
    return (
      t.title.toLowerCase().includes(query) ||
      t.artist.toLowerCase().includes(query) ||
      t.album.toLowerCase().includes(query)
    );
  });

  const stats = document.getElementById("library-stats");
  const dsdCount = filteredTracks.filter((t) => t.is_dsd).length;
  const masterCount = filteredTracks.filter((t) => t.is_hires && !t.is_dsd).length;
  stats.textContent = `${filteredTracks.length} 首曲目 · ${masterCount} 母带 · ${dsdCount} DSD`;

  const list = document.getElementById("track-list");
  list.textContent = "";
  if (filteredTracks.length === 0) {
    const hint = document.createElement("div");
    hint.className = "empty-hint";
    hint.textContent = "暂无匹配曲目 — 点击右上角「+ 导入音乐目录」开始扫描";
    list.appendChild(hint);
    return;
  }
  const frag = document.createDocumentFragment();
  filteredTracks.forEach((t) => {
    const row = document.createElement("div");
    row.className = "track-item" + (t.path === currentTrackPath ? " active" : "");

    const mainDiv = document.createElement("div");
    mainDiv.className = "track-main";
    const titleDiv = document.createElement("div");
    titleDiv.className = "track-title";
    titleDiv.textContent = t.title;
    const subDiv = document.createElement("div");
    subDiv.className = "track-sub";
    subDiv.textContent = `${t.artist} · ${t.album}`;
    mainDiv.appendChild(titleDiv);
    mainDiv.appendChild(subDiv);

    const rightDiv = document.createElement("div");
    rightDiv.className = "track-right";
    const badgeSpan = document.createElement("span");
    const badgeClass = t.is_dsd ? "dsd" : t.is_hires ? "hires" : "std";
    badgeSpan.className = `fmt-badge ${badgeClass}`;
    badgeSpan.textContent = t.is_dsd
      ? `DSD ${(t.sample_rate / 1_000_000).toFixed(1)}M`
      : `${t.codec} ${Math.round(t.sample_rate / 1000)}k/${t.bits_per_sample}b`;
    const durSpan = document.createElement("span");
    durSpan.className = "track-dur";
    durSpan.textContent = fmtTime(t.duration_ms);
    rightDiv.appendChild(badgeSpan);
    rightDiv.appendChild(durSpan);

    row.appendChild(mainDiv);
    row.appendChild(rightDiv);
    row.addEventListener("click", () => playTrackByPath(t.path));
    frag.appendChild(row);
  });
  list.appendChild(frag);
}

async function playTrackByPath(path) {
  currentTrackPath = path;
  renderTrackList();
  await invoke("play_track", { path });
}

function playRelative(delta) {
  if (filteredTracks.length === 0) return;
  let idx = filteredTracks.findIndex((t) => t.path === currentTrackPath);
  if (shuffleOn && filteredTracks.length > 1) {
    let nextIdx = idx;
    while (nextIdx === idx) {
      nextIdx = Math.floor(Math.random() * filteredTracks.length);
    }
    playTrackByPath(filteredTracks[nextIdx].path);
    return;
  }
  if (idx < 0) idx = 0;
  else idx = (idx + delta + filteredTracks.length) % filteredTracks.length;
  playTrackByPath(filteredTracks[idx].path);
}

// Poll Rust engine snapshot at 20 Hz
async function pollSnapshot() {
  try {
    const snap = await invoke("get_state");
    latestSnapshot = snap;
    if (snap.tube_status) {
      latestTubeStatus = snap.tube_status;
      syncTubeControlsUI();
    }

    if (snap.track && snap.track.path !== currentTrackPath) {
      currentTrackPath = snap.track.path;
      renderTrackList();
    }

    if (snap.track_ended_seq > lastEndedSeq) {
      lastEndedSeq = snap.track_ended_seq;
      if (repeatOn && filteredTracks.length > 0) {
        playRelative(1);
      }
    }

    const titleEl = document.getElementById("now-title");
    const artistEl = document.getElementById("now-artist");
    const albumEl = document.getElementById("now-album");
    const specEl = document.getElementById("now-spec");
    const badgesEl = document.getElementById("badge-strip");
    const coverImg = document.getElementById("cover-img");
    const placeholder = document.getElementById("artwork-placeholder");

    if (snap.cover_rev !== lastCoverRev) {
      lastCoverRev = snap.cover_rev;
      currentCoverUri = await invoke("get_cover");
    }

    if (snap.track) {
      titleEl.textContent = snap.track.title;
      artistEl.textContent = snap.track.artist;
      albumEl.textContent = snap.track.album;
      specEl.textContent = fmtSpec(snap.track);
      document.getElementById("cassette-title").textContent = snap.track.title;
      document.getElementById("cassette-spec").textContent = fmtSpec(snap.track);

      badgesEl.textContent = "";
      if (snap.track.is_dsd) {
        const sp = document.createElement("span");
        sp.className = "hr-logo";
        sp.textContent = "DSD DIRECT";
        badgesEl.appendChild(sp);
      } else if (snap.track.is_hires) {
        const sp = document.createElement("span");
        sp.className = "hr-logo";
        sp.textContent = `MASTER ${snap.track.bits_per_sample}-BIT`;
        badgesEl.appendChild(sp);
      }
    }

    if (currentCoverUri) {
      if (coverImg.src !== currentCoverUri) coverImg.src = currentCoverUri;
      coverImg.style.display = "block";
      placeholder.style.display = "none";
    } else {
      coverImg.style.display = "none";
      placeholder.style.display = "flex";
    }

    // VU meters
    const dbL = Math.min(100, Math.pow(snap.peak_l || 0, 0.55) * 100);
    const dbR = Math.min(100, Math.pow(snap.peak_r || 0, 0.55) * 100);
    document.getElementById("vu-l").style.width = `${dbL.toFixed(1)}%`;
    document.getElementById("vu-r").style.width = `${dbR.toFixed(1)}%`;

    // Seek & Time
    document.getElementById("time-cur").textContent = fmtTime(snap.position_ms);
    document.getElementById("time-dur").textContent = fmtTime(snap.duration_ms);
    if (!isSeeking && snap.duration_ms > 0) {
      const pct = Math.min(1000, Math.round((snap.position_ms / snap.duration_ms) * 1000));
      document.getElementById("seek-slider").value = String(pct);
    }

    // Play/Pause icon
    document.getElementById("btn-play").textContent = snap.state === "Playing" ? "❚❚" : "▶";

    // Signal Path Bar
    document.getElementById("signal-path").textContent = snap.signal_path || "Idle";
    const dot = document.getElementById("signal-dot");
    dot.className = "signal-dot";
    if (snap.active_stream) {
      dot.classList.add(snap.active_stream.bit_perfect ? "bitperfect" : "shared");
    }
    document.getElementById("error-toast").textContent = snap.last_error || "";
  } catch (e) {
    // ignore transient poll errors
  }
}

// =========================================================================
// 60 fps Original Multi-Material High-Precision Canvas Cassette Deck (1280x720)
// =========================================================================
function drawCassette() {
  const view = document.getElementById("view-cassette");
  if (view.classList.contains("active")) {
    const canvas = document.getElementById("cassette-canvas");
    const ctx = canvas.getContext("2d");
    const W = canvas.width;
    const H = canvas.height;
    const snap = latestSnapshot;
    const playing = snap && snap.state === "Playing";
    const track = snap ? snap.track : null;
    const progress =
      snap && snap.duration_ms > 0
        ? Math.min(1, Math.max(0, snap.position_ms / snap.duration_ms))
        : 0.28;
    const peak = snap ? Math.max(snap.peak_l || 0, snap.peak_r || 0) : 0;

    if (playing) {
      cassetteAngle -= 0.032;
    }

    const themeKey = pickCassetteThemeKey(track);
    const th = CASSETTE_THEMES[themeKey] || CASSETTE_THEMES.ceramic_iv;

    ctx.clearRect(0, 0, W, H);

    // Subtle deck ambient backdrop
    const bgGrad = ctx.createRadialGradient(W * 0.5, H * 0.44, 60, W * 0.5, H * 0.5, W * 0.65);
    bgGrad.addColorStop(0, "#1d1b18");
    bgGrad.addColorStop(1, "#09090c");
    ctx.fillStyle = bgGrad;
    ctx.fillRect(0, 0, W, H);

    // Cassette outer coordinates (crisp 1280x720 composition)
    const bx = 56;
    const by = 40;
    const bw = W - 112; // 1168
    const bh = H - 80;  // 640
    const br = 30;

    // Grounded drop shadow
    ctx.save();
    ctx.shadowColor = "rgba(0, 0, 0, 0.78)";
    ctx.shadowBlur = 38;
    ctx.shadowOffsetY = 18;
    roundRect(ctx, bx, by, bw, bh, br);
    ctx.fillStyle = th.shellGrad[1];
    ctx.fill();
    ctx.restore();

    // Main cassette shell body
    const shellGrad = ctx.createLinearGradient(bx, by, bx + bw, by + bh);
    shellGrad.addColorStop(0, th.shellGrad[0]);
    shellGrad.addColorStop(0.48, th.shellGrad[1]);
    shellGrad.addColorStop(1, th.shellGrad[2]);
    roundRect(ctx, bx, by, bw, bh, br);
    ctx.fillStyle = shellGrad;
    ctx.fill();

    // Fine material texture (horizontal brushed grain OR internal translucent ribs)
    ctx.save();
    roundRect(ctx, bx, by, bw, bh, br);
    ctx.clip();

    if (th.translucent) {
      // Subtle internal structural ribs & tape routing shadows for translucent shells
      ctx.strokeStyle = th.ribColor || "rgba(255,255,255,0.08)";
      ctx.lineWidth = 2;
      for (let rx = bx + 80; rx < bx + bw - 60; rx += 64) {
        ctx.beginPath();
        ctx.moveTo(rx, by + 18);
        ctx.lineTo(rx, by + 76);
        ctx.moveTo(rx, by + bh - 120);
        ctx.lineTo(rx, by + bh - 18);
        ctx.stroke();
      }
      // Subtle internal tape chamber arcs
      ctx.fillStyle = "rgba(0, 0, 0, 0.24)";
      ctx.beginPath();
      ctx.arc(W * 0.33, by + 318, 172, 0, Math.PI * 2);
      ctx.arc(W * 0.67, by + 318, 172, 0, Math.PI * 2);
      ctx.fill();
    } else if (th.brushAlpha > 0) {
      ctx.strokeStyle = `rgba(255, 255, 255, ${th.brushAlpha})`;
      ctx.lineWidth = 1;
      for (let ly = by + 4; ly < by + bh; ly += 4) {
        ctx.beginPath();
        ctx.moveTo(bx, ly);
        ctx.lineTo(bx + bw, ly);
        ctx.stroke();
      }
    }

    // Top inner highlight bevel & bottom shade bevel
    ctx.strokeStyle = th.bevelLight;
    ctx.lineWidth = 3;
    roundRect(ctx, bx + 2, by + 2, bw - 4, bh - 4, br - 2);
    ctx.stroke();

    // Recessed perimeter seam groove
    ctx.strokeStyle = th.bevelDark;
    ctx.lineWidth = 1.5;
    roundRect(ctx, bx + 14, by + 14, bw - 28, bh - 28, br - 8);
    ctx.stroke();
    ctx.restore();

    // Crisp outer rim
    roundRect(ctx, bx, by, bw, bh, br);
    ctx.lineWidth = 2.2;
    ctx.strokeStyle = th.shellBorder;
    ctx.stroke();

    // Corner machined Phillips screws
    drawScrew(ctx, bx + 42, by + 42, 14, 0.35, th);
    drawScrew(ctx, bx + bw - 42, by + 42, 14, -0.45, th);
    drawScrew(ctx, bx + 42, by + bh - 42, 14, 0.72, th);
    drawScrew(ctx, bx + bw - 42, by + bh - 42, 14, -0.18, th);

    // Recessed Sticker Label Zone
    const lx = bx + 78;
    const ly = by + 48;
    const lw = bw - 156; // 1012
    const lh = 412;
    roundRect(ctx, lx, ly, lw, lh, 18);
    ctx.fillStyle = th.labelBg;
    ctx.fill();
    ctx.lineWidth = 1.8;
    ctx.strokeStyle = th.labelBorder;
    ctx.stroke();

    // Label top colored header bar
    ctx.save();
    roundRect(ctx, lx, ly, lw, lh, 18);
    ctx.clip();
    const hdrGrad = ctx.createLinearGradient(lx, ly, lx + lw, ly + 72);
    hdrGrad.addColorStop(0, th.headerGrad[0]);
    hdrGrad.addColorStop(1, th.headerGrad[1]);
    ctx.fillStyle = hdrGrad;
    ctx.fillRect(lx, ly, lw, 68);

    // Subtle sheen on header bar
    const hSheen = ctx.createLinearGradient(lx, ly, lx, ly + 68);
    hSheen.addColorStop(0, "rgba(255,255,255,0.22)");
    hSheen.addColorStop(0.5, "rgba(255,255,255,0.0)");
    ctx.fillStyle = hSheen;
    ctx.fillRect(lx, ly, lw, 68);

    // Memo ruled lines below header
    ctx.strokeStyle = th.lineColor;
    ctx.lineWidth = 1;
    for (let i = 0; i < 3; i++) {
      const ruleY = ly + 106 + i * 32;
      ctx.beginPath();
      ctx.moveTo(lx + 34, ruleY);
      ctx.lineTo(lx + lw - 34, ruleY);
      ctx.stroke();
    }
    ctx.restore();

    // Header text: Brand + Shell Model (left), Type + Duration (right)
    ctx.fillStyle = th.headerText;
    ctx.font = "800 22px 'Segoe UI', sans-serif";
    ctx.textAlign = "left";
    ctx.fillText(`PARADOXFIST  ·  ${th.label}`, lx + 30, ly + 42);

    ctx.font = "700 17px 'Segoe UI', sans-serif";
    ctx.textAlign = "right";
    const durMin = snap && snap.duration_ms > 0 ? `${Math.max(1, Math.round(snap.duration_ms / 60000))} MIN` : th.seriesTag;
    ctx.fillText(`${th.subtitle}  ·  ${durMin}`, lx + lw - 30, ly + 41);
    ctx.textAlign = "left";

    // Side A emblem on left of memo area
    roundRect(ctx, lx + 32, ly + 82, 42, 42, 8);
    ctx.fillStyle = th.accent;
    ctx.fill();
    ctx.fillStyle = th.headerText;
    ctx.font = "800 24px 'Segoe UI', sans-serif";
    ctx.textAlign = "center";
    ctx.fillText("A", lx + 53, ly + 112);

    // Track Title & Artist printed on memo lines
    ctx.textAlign = "left";
    ctx.fillStyle = th.titleText;
    ctx.font = "700 26px 'Microsoft YaHei UI', 'Segoe UI', sans-serif";
    const displayTitle = track ? truncateCanvasText(ctx, track.title, lw - 240) : "INSERT LOSSLESS OR DSD AUDIO";
    ctx.fillText(displayTitle, lx + 92, ly + 102);

    ctx.fillStyle = th.artistText;
    ctx.font = "500 17px 'Microsoft YaHei UI', 'Segoe UI', sans-serif";
    const subLine = track ? `${track.artist}  —  ${fmtSpec(track)}` : "PARADOXFIST BIT-PERFECT REFERENCE DECK";
    ctx.fillText(truncateCanvasText(ctx, subLine, lw - 240), lx + 92, ly + 132);

    // Side index / live time on right of memo area
    ctx.textAlign = "right";
    ctx.fillStyle = th.artistText;
    ctx.font = "700 18px 'Consolas', 'Segoe UI', monospace";
    const timeStr = snap && snap.duration_ms > 0 ? `${fmtTime(snap.position_ms)} / ${fmtTime(snap.duration_ms)}` : "00:00 / 00:00";
    ctx.fillText(timeStr, lx + lw - 34, ly + 102);
    ctx.textAlign = "left";

    // Center Recessed Viewing Window
    const wx = lx + 116;
    const wy = ly + 168;
    const ww = lw - 232; // 780
    const wh = 204;

    // Outer metallic window bezel
    roundRect(ctx, wx - 8, wy - 8, ww + 16, wh + 16, 26);
    ctx.fillStyle = th.windowFrame;
    ctx.fill();
    ctx.lineWidth = 2;
    ctx.strokeStyle = th.labelBorder;
    ctx.stroke();

    // Inner dark glass bay (clipped)
    ctx.save();
    roundRect(ctx, wx, wy, ww, wh, 20);
    ctx.fillStyle = th.windowBg;
    ctx.fill();
    ctx.clip();

    // Dual Tape Packs (left supply reel shrinks as progress 0->1, right take-up grows)
    const leftX = wx + 178;
    const rightX = wx + ww - 178;
    const reelY = wy + wh * 0.5;
    const leftTapeR = 68 + (1 - progress) * 58;
    const rightTapeR = 68 + progress * 58;

    // Magnetic tape ribbon connecting bottom of both packs
    ctx.beginPath();
    ctx.moveTo(leftX - leftTapeR + 6, reelY + leftTapeR * 0.6);
    ctx.lineTo(wx + 24, wy + wh - 14);
    ctx.lineTo(wx + ww - 24, wy + wh - 14);
    ctx.lineTo(rightX + rightTapeR - 6, reelY + rightTapeR * 0.6);
    ctx.strokeStyle = "#3c2e20";
    ctx.lineWidth = 4;
    ctx.stroke();

    // Left & Right tape wound packs with concentric sheen
    drawTapePackHiRes(ctx, leftX, reelY, leftTapeR, th);
    drawTapePackHiRes(ctx, rightX, reelY, rightTapeR, th);

    // Center level bridge plate + measurement scale
    const bridgeW = 192;
    const bridgeH = 128;
    const bridgeX = W * 0.5 - bridgeW * 0.5;
    const bridgeY = reelY - bridgeH * 0.5;
    roundRect(ctx, bridgeX, bridgeY, bridgeW, bridgeH, 12);
    ctx.fillStyle = "rgba(18, 18, 24, 0.86)";
    ctx.fill();
    ctx.strokeStyle = "rgba(255, 255, 255, 0.12)";
    ctx.lineWidth = 1.5;
    ctx.stroke();

    // Scale tick marks across window bridge
    const tickStart = bridgeX + 22;
    const tickStep = (bridgeW - 44) / 10;
    for (let i = 0; i <= 10; i++) {
      const tx = tickStart + i * tickStep;
      const major = i % 5 === 0;
      ctx.fillStyle = major ? th.accent : "rgba(255, 255, 255, 0.35)";
      ctx.fillRect(tx - 1, reelY - (major ? 16 : 9), 2, major ? 32 : 18);
    }
    // Live subtle progress needle indicator on bridge
    const needleX = tickStart + progress * (bridgeW - 44);
    ctx.fillStyle = "#f5d77f";
    ctx.fillRect(needleX - 1.5, reelY - 22, 3, 44);

    // Subtle live audio level glow bar inside bridge bottom
    const glowW = (bridgeW - 36) * Math.min(1, Math.pow(peak, 0.6));
    ctx.fillStyle = "rgba(212, 175, 55, 0.45)";
    ctx.fillRect(bridgeX + 18, bridgeY + bridgeH - 14, glowW, 4);

    ctx.fillStyle = "rgba(220, 220, 232, 0.55)";
    ctx.font = "700 12px 'Consolas', monospace";
    ctx.textAlign = "center";
    ctx.fillText("100        50        0", W * 0.5, bridgeY + 24);
    ctx.textAlign = "left";

    // Precision 6-tooth rotating reel hubs
    // Physically, smaller reel spins slightly faster; subtle differential looks super authentic
    const leftAngle = cassetteAngle * (1.0 + progress * 0.35);
    const rightAngle = cassetteAngle * (1.35 - progress * 0.35);
    drawReelHubHiRes(ctx, leftX, reelY, leftAngle, th);
    drawReelHubHiRes(ctx, rightX, reelY, rightAngle, th);

    // Diagonal glass reflection highlight across viewing window
    const glassGrad = ctx.createLinearGradient(wx, wy, wx + ww * 0.7, wy + wh);
    glassGrad.addColorStop(0, "rgba(255, 255, 255, 0.13)");
    glassGrad.addColorStop(0.28, "rgba(255, 255, 255, 0.03)");
    glassGrad.addColorStop(0.55, "rgba(255, 255, 255, 0.0)");
    glassGrad.addColorStop(1, "rgba(255, 255, 255, 0.05)");
    ctx.fillStyle = glassGrad;
    ctx.fillRect(wx, wy, ww, wh);
    ctx.restore();

    // Window inner stroke
    roundRect(ctx, wx, wy, ww, wh, 20);
    ctx.strokeStyle = "rgba(255, 255, 255, 0.12)";
    ctx.lineWidth = 1.5;
    ctx.stroke();

    // Sculpted Bottom Trapezoid Tape-Head Housing
    const txTopL = bx + 225;
    const txTopR = bx + bw - 225;
    const txBotL = bx + 178;
    const txBotR = bx + bw - 178;
    const tyTop = by + bh - 128;
    const tyBot = by + bh;

    ctx.save();
    ctx.beginPath();
    ctx.moveTo(txBotL, tyBot);
    ctx.lineTo(txTopL, tyTop);
    ctx.lineTo(txTopR, tyTop);
    ctx.lineTo(txBotR, tyBot);
    ctx.closePath();
    const trapGrad = ctx.createLinearGradient(0, tyTop, 0, tyBot);
    trapGrad.addColorStop(0, th.trapGrad[0]);
    trapGrad.addColorStop(1, th.trapGrad[1]);
    ctx.fillStyle = trapGrad;
    ctx.fill();
    ctx.lineWidth = 2.2;
    ctx.strokeStyle = th.shellBorder;
    ctx.stroke();

    // Top bevel highlight on trapezoid
    ctx.beginPath();
    ctx.moveTo(txTopL + 4, tyTop + 2);
    ctx.lineTo(txTopR - 4, tyTop + 2);
    ctx.strokeStyle = th.bevelLight;
    ctx.lineWidth = 2;
    ctx.stroke();
    ctx.restore();

    // Center screw inside trapezoid
    drawScrew(ctx, W * 0.5, tyTop + 34, 12, 0.15, th);

    // Capstan drive holes & alignment pin recesses
    [txBotL + 118, txBotR - 118].forEach((cx) => {
      ctx.beginPath();
      ctx.arc(cx, tyBot - 52, 22, 0, Math.PI * 2);
      ctx.fillStyle = "#08080b";
      ctx.fill();
      ctx.lineWidth = 3;
      ctx.strokeStyle = th.bevelDark;
      ctx.stroke();

      ctx.beginPath();
      ctx.arc(cx, tyBot - 52, 16, 0, Math.PI * 2);
      ctx.strokeStyle = "rgba(255,255,255,0.12)";
      ctx.lineWidth = 1.2;
      ctx.stroke();
    });

    // Inner alignment slots
    [txBotL + 214, txBotR - 214].forEach((cx) => {
      roundRect(ctx, cx - 16, tyBot - 68, 32, 26, 7);
      ctx.fillStyle = "#09090d";
      ctx.fill();
      ctx.strokeStyle = th.bevelDark;
      ctx.lineWidth = 2;
      ctx.stroke();
    });

    // Bottom center copper-felt pressure pad recess
    roundRect(ctx, W * 0.5 - 38, tyBot - 22, 76, 16, 4);
    ctx.fillStyle = "#16120e";
    ctx.fill();
    ctx.fillStyle = "#8a6835";
    ctx.fillRect(W * 0.5 - 24, tyBot - 16, 48, 6);
  }
  requestAnimationFrame(drawCassette);
}

function truncateCanvasText(ctx, str, maxW) {
  if (ctx.measureText(str).width <= maxW) return str;
  let s = str;
  while (s.length > 3 && ctx.measureText(s + "…").width > maxW) {
    s = s.slice(0, -1);
  }
  return s + "…";
}

function drawScrew(ctx, cx, cy, r, angle, th) {
  ctx.save();
  ctx.translate(cx, cy);
  ctx.beginPath();
  ctx.arc(0, 0, r + 2.5, 0, Math.PI * 2);
  ctx.fillStyle = "rgba(0,0,0,0.38)";
  ctx.fill();

  const sg = ctx.createRadialGradient(-r * 0.3, -r * 0.3, 1, 0, 0, r);
  sg.addColorStop(0, th.screwRim);
  sg.addColorStop(1, th.screwFill);
  ctx.beginPath();
  ctx.arc(0, 0, r, 0, Math.PI * 2);
  ctx.fillStyle = sg;
  ctx.fill();
  ctx.strokeStyle = "rgba(0,0,0,0.55)";
  ctx.lineWidth = 1.2;
  ctx.stroke();

  ctx.rotate(angle);
  ctx.strokeStyle = "rgba(10, 10, 14, 0.85)";
  ctx.lineWidth = 2.6;
  ctx.lineCap = "round";
  ctx.beginPath();
  ctx.moveTo(-r * 0.52, 0);
  ctx.lineTo(r * 0.52, 0);
  ctx.moveTo(0, -r * 0.52);
  ctx.lineTo(0, r * 0.52);
  ctx.stroke();
  ctx.restore();
}

function drawTapePackHiRes(ctx, cx, cy, r, th) {
  ctx.save();
  ctx.beginPath();
  ctx.arc(cx, cy, r, 0, Math.PI * 2);
  ctx.fillStyle = th.tapeColor;
  ctx.fill();

  // Concentric magnetic-tape winding rings
  ctx.strokeStyle = th.tapeSheen;
  ctx.lineWidth = 1;
  for (let rr = 58; rr < r - 2; rr += 6) {
    ctx.beginPath();
    ctx.arc(cx, cy, rr, 0, Math.PI * 2);
    ctx.stroke();
  }

  // Outer tape edge rim
  ctx.beginPath();
  ctx.arc(cx, cy, r, 0, Math.PI * 2);
  ctx.strokeStyle = "rgba(255, 255, 255, 0.14)";
  ctx.lineWidth = 1.5;
  ctx.stroke();
  ctx.restore();
}

function drawReelHubHiRes(ctx, cx, cy, angle, th) {
  ctx.save();
  ctx.translate(cx, cy);
  ctx.rotate(angle);

  // Outer flange ring
  ctx.beginPath();
  ctx.arc(0, 0, 52, 0, Math.PI * 2);
  ctx.fillStyle = th.hubInner;
  ctx.fill();
  ctx.lineWidth = 4;
  ctx.strokeStyle = th.hubOuter;
  ctx.stroke();

  // Inner metallic ring
  ctx.beginPath();
  ctx.arc(0, 0, 38, 0, Math.PI * 2);
  ctx.strokeStyle = "rgba(255, 255, 255, 0.15)";
  ctx.lineWidth = 1.5;
  ctx.stroke();

  // 3 wide precision radial cutouts / spokes + 6 inner gear teeth
  for (let i = 0; i < 3; i++) {
    const a = (i * Math.PI * 2) / 3;
    ctx.save();
    ctx.rotate(a);
    ctx.fillStyle = th.hubSpoke;
    roundRect(ctx, -4.5, -46, 9, 24, 3);
    ctx.fill();
    ctx.restore();
  }

  // Center hollow spindle with 6 interlocking drive teeth
  ctx.beginPath();
  ctx.arc(0, 0, 22, 0, Math.PI * 2);
  ctx.fillStyle = "#060609";
  ctx.fill();
  ctx.lineWidth = 2.5;
  ctx.strokeStyle = th.hubOuter;
  ctx.stroke();

  for (let i = 0; i < 6; i++) {
    const a = (i * Math.PI) / 3;
    ctx.save();
    ctx.rotate(a);
    ctx.fillStyle = th.hubOuter;
    ctx.fillRect(-3, -22, 6, 8);
    ctx.restore();
  }
  ctx.restore();
}

function roundRect(ctx, x, y, w, h, r) {
  ctx.beginPath();
  ctx.moveTo(x + r, y);
  ctx.lineTo(x + w - r, y);
  ctx.quadraticCurveTo(x + w, y, x + w, y + r);
  ctx.lineTo(x + w, y + h - r);
  ctx.quadraticCurveTo(x + w, y + h, x + w - r, y + h);
  ctx.lineTo(x + r, y + h);
  ctx.quadraticCurveTo(x, y + h, x, y + h - r);
  ctx.lineTo(x, y + r);
  ctx.quadraticCurveTo(x, y, x + r, y);
  ctx.closePath();
}

// Wire DOM events
async function bootstrap() {
  initEqSliders();
  initCassettePicker();

  // Navigation tabs
  document.querySelectorAll(".tab-btn").forEach((btn) => {
    btn.addEventListener("click", () => {
      document.querySelectorAll(".tab-btn").forEach((b) => b.classList.remove("active"));
      btn.classList.add("active");
      const target = btn.dataset.view;
      document.querySelectorAll(".stage-view").forEach((v) => v.classList.remove("active"));
      document.getElementById(`view-${target}`).classList.add("active");
    });
  });

  // Library actions
  document.getElementById("btn-add-folder").addEventListener("click", async () => {
    const added = await invoke("pick_and_scan_folder");
    if (added >= 0) await loadTracks();
  });
  document.getElementById("btn-open-file").addEventListener("click", async () => {
    await invoke("pick_and_play_file");
  });
  document.getElementById("btn-rescan").addEventListener("click", async () => {
    await invoke("rescan_all");
    await loadTracks();
  });
  document.getElementById("search-input").addEventListener("input", renderTrackList);
  document.querySelectorAll(".filter-pill").forEach((p) => {
    p.addEventListener("click", async () => {
      document.querySelectorAll(".filter-pill").forEach((x) => x.classList.remove("active"));
      p.classList.add("active");
      currentFilter = p.dataset.filter;
      await loadTracks();
    });
  });

  // Transport controls
  document.getElementById("btn-play").addEventListener("click", () => invoke("toggle_pause"));
  document.getElementById("btn-stop").addEventListener("click", () => invoke("stop_playback"));
  document.getElementById("btn-prev").addEventListener("click", () => playRelative(-1));
  document.getElementById("btn-next").addEventListener("click", () => playRelative(1));

  const btnShuffle = document.getElementById("btn-shuffle");
  btnShuffle.addEventListener("click", () => {
    shuffleOn = !shuffleOn;
    btnShuffle.classList.toggle("active", shuffleOn);
  });
  const btnRepeat = document.getElementById("btn-repeat");
  btnRepeat.classList.add("active");
  btnRepeat.addEventListener("click", () => {
    repeatOn = !repeatOn;
    btnRepeat.classList.toggle("active", repeatOn);
  });

  // Seek slider (pointer + keyboard safe; emits exactly one seek_to per drag or key change)
  const seekSlider = document.getElementById("seek-slider");
  let suppressNextSeekChange = false;
  const commitSeek = async () => {
    if (latestSnapshot && latestSnapshot.duration_ms > 0) {
      const targetMs = Math.round((parseInt(seekSlider.value, 10) / 1000) * latestSnapshot.duration_ms);
      await invoke("seek_to", { ms: targetMs });
    }
    isSeeking = false;
  };
  seekSlider.addEventListener("pointerdown", () => {
    isSeeking = true;
    suppressNextSeekChange = false;
  });
  seekSlider.addEventListener("input", () => {
    if (latestSnapshot && latestSnapshot.duration_ms > 0) {
      const previewMs = Math.round((parseInt(seekSlider.value, 10) / 1000) * latestSnapshot.duration_ms);
      document.getElementById("time-cur").textContent = fmtTime(previewMs);
    }
  });
  seekSlider.addEventListener("change", () => {
    if (suppressNextSeekChange) {
      suppressNextSeekChange = false;
      return;
    }
    commitSeek();
  });
  window.addEventListener("pointerup", () => {
    if (isSeeking) {
      suppressNextSeekChange = true;
      commitSeek();
      setTimeout(() => { suppressNextSeekChange = false; }, 0);
    }
  });
  window.addEventListener("pointercancel", () => {
    isSeeking = false;
    suppressNextSeekChange = false;
  });

  // Volume slider
  const volSlider = document.getElementById("vol-slider");
  volSlider.addEventListener("input", () => {
    const pct = parseInt(volSlider.value, 10);
    document.getElementById("vol-pct").textContent = `${pct}%`;
    dspState.volume = pct / 100.0;
    pushDspSettings();
  });

  // Quick DSP toggles on cover page
  document.getElementById("quick-direct").addEventListener("click", () => {
    dspState.direct_source = !dspState.direct_source;
    pushDspSettings();
  });
  document.getElementById("quick-hf").addEventListener("click", () => {
    dspState.direct_source = false;
    dspState.hf_restore.enabled = !dspState.hf_restore.enabled;
    pushDspSettings();
  });
  document.getElementById("quick-vinyl").addEventListener("click", () => {
    dspState.direct_source = false;
    dspState.vinyl_enabled = !dspState.vinyl_enabled;
    pushDspSettings();
  });
  document.getElementById("quick-eq").addEventListener("click", () => {
    dspState.direct_source = false;
    dspState.eq.enabled = !dspState.eq.enabled;
    pushDspSettings();
  });
  document.getElementById("quick-tube").addEventListener("click", () => {
    dspState.direct_source = false;
    tubeState.enabled = !tubeState.enabled;
    pushTubeSettings();
    pushDspSettings();
  });

  // NAM Tube Stage controls
  document.getElementById("chk-tube").addEventListener("change", (e) => {
    tubeState.enabled = e.target.checked;
    if (e.target.checked && dspState.direct_source) {
      dspState.direct_source = false;
      pushDspSettings();
    }
    pushTubeSettings();
  });
  document.getElementById("chk-tube-norm").addEventListener("change", (e) => {
    tubeState.loudness_normalize = e.target.checked;
    pushTubeSettings();
  });
  document.getElementById("rng-tube-in").addEventListener("input", (e) => {
    tubeState.input_gain_db = parseFloat(e.target.value);
    pushTubeSettings();
  });
  document.getElementById("rng-tube-out").addEventListener("input", (e) => {
    tubeState.output_gain_db = parseFloat(e.target.value);
    pushTubeSettings();
  });
  document.getElementById("rng-tube-wet").addEventListener("input", (e) => {
    tubeState.wet = parseInt(e.target.value, 10) / 100.0;
    pushTubeSettings();
  });
  document.getElementById("rng-tube-slim").addEventListener("input", (e) => {
    tubeState.slim = parseFloat(e.target.value);
    pushTubeSettings();
  });
  document.getElementById("sel-tube-model").addEventListener("change", async (e) => {
    const id = e.target.value;
    if (!id) return;
    try {
      await invoke("load_tube_model", { modelId: id });
    } catch (err) {
      console.error("load_tube_model failed:", err);
    }
  });
  document.getElementById("btn-tube-import").addEventListener("click", async () => {
    try {
      const ok = await invoke("pick_and_load_tube_model");
      if (ok && !tubeState.enabled) {
        tubeState.enabled = true;
        pushTubeSettings();
      }
    } catch (err) {
      console.error("pick_and_load_tube_model failed:", err);
    }
  });
  document.getElementById("btn-tube-refresh").addEventListener("click", refreshTubeModels);
  document.getElementById("btn-tube-clear").addEventListener("click", async () => {
    try {
      await invoke("clear_tube_model");
      document.getElementById("sel-tube-model").value = "";
    } catch (err) {
      console.error("clear_tube_model failed:", err);
    }
  });

  // Sound settings card controls
  document.getElementById("chk-direct").addEventListener("change", (e) => {
    dspState.direct_source = e.target.checked;
    pushDspSettings();
  });
  document.getElementById("chk-hf").addEventListener("change", (e) => {
    dspState.hf_restore.enabled = e.target.checked;
    if (e.target.checked) dspState.direct_source = false;
    pushDspSettings();
  });
  document.getElementById("chk-hf-auto-lossy").addEventListener("change", (e) => {
    dspState.hf_restore.auto_lossy_only = e.target.checked;
    pushDspSettings();
  });
  document.getElementById("chk-hf-upsample").addEventListener("change", (e) => {
    dspState.hf_restore.upsample_2x = e.target.checked;
    if (e.target.checked) {
      dspState.hf_restore.enabled = true;
      dspState.direct_source = false;
    }
    pushDspSettings();
  });
  document.querySelectorAll("#hf-modes .mode-card").forEach((btn) => {
    btn.addEventListener("click", () => {
      dspState.hf_restore.strength = btn.dataset.strength;
      dspState.hf_restore.enabled = true;
      dspState.direct_source = false;
      pushDspSettings();
    });
  });
  document.getElementById("chk-vinyl").addEventListener("change", (e) => {
    dspState.vinyl_enabled = e.target.checked;
    if (e.target.checked) dspState.direct_source = false;
    pushDspSettings();
  });
  document.querySelectorAll("#vinyl-modes .mode-card").forEach((btn) => {
    btn.addEventListener("click", () => {
      dspState.vinyl_mode = btn.dataset.mode;
      dspState.vinyl_enabled = true;
      dspState.direct_source = false;
      pushDspSettings();
    });
  });
  document.querySelectorAll("#vinyl-intensity .intensity-btn").forEach((btn) => {
    btn.addEventListener("click", () => {
      dspState.vinyl_intensity = btn.dataset.intensity;
      dspState.vinyl_enabled = true;
      dspState.direct_source = false;
      pushDspSettings();
    });
  });
  document.getElementById("chk-eq").addEventListener("change", (e) => {
    dspState.eq.enabled = e.target.checked;
    if (e.target.checked) dspState.direct_source = false;
    pushDspSettings();
  });
  document.getElementById("chk-auto-preamp").addEventListener("change", (e) => {
    dspState.eq.auto_preamp = e.target.checked;
    pushDspSettings();
  });
  document.getElementById("sel-eq-preset").addEventListener("change", (e) => {
    const p = EQ_PRESETS[e.target.value];
    if (p) {
      dspState.eq.gains_db = [...p];
      syncEqSlidersUI();
      pushDspSettings();
    }
  });

  // DAC / Output controls
  document.getElementById("sel-backend").addEventListener("change", () => renderDeviceSelect());
  document.getElementById("btn-refresh-dev").addEventListener("click", loadDevices);
  document.getElementById("btn-apply-output").addEventListener("click", applyOutputConfig);

  // Fullscreen, system tray, sidebar collapse & proportional UI scaling
  let isFs = false;
  const btnFullscreen = document.getElementById("btn-fullscreen");
  const btnTray = document.getElementById("btn-tray");
  const btnSidebar = document.getElementById("btn-toggle-sidebar");
  const workspaceEl = document.querySelector(".workspace");

  function updateResponsiveScale() {
    const vw = window.innerWidth || 1120;
    const vh = window.innerHeight || 740;
    const raw = Math.min(vw / 1120, vh / 740);
    const scale = Math.max(1.0, Math.min(1.85, raw));
    document.documentElement.style.setProperty("--ui-scale", scale.toFixed(3));
  }

  function applyFullscreenUI(fs) {
    isFs = Boolean(fs);
    document.body.classList.toggle("is-fullscreen", isFs);
    btnFullscreen.classList.toggle("active", isFs);
    btnFullscreen.textContent = isFs ? "⛶ 退出全屏" : "⛶ 全屏";
    updateResponsiveScale();
  }

  async function doToggleFullscreen() {
    try {
      const next = await invoke("toggle_fullscreen");
      applyFullscreenUI(next);
    } catch (e) {
      console.error("toggle_fullscreen failed:", e);
    }
  }

  btnFullscreen.addEventListener("click", doToggleFullscreen);
  btnTray.addEventListener("click", async () => {
    try {
      await invoke("minimize_to_tray");
    } catch (e) {
      console.error("minimize_to_tray failed:", e);
    }
  });
  btnSidebar.addEventListener("click", () => {
    const collapsed = workspaceEl.classList.toggle("sidebar-collapsed");
    btnSidebar.classList.toggle("active", collapsed);
  });
  document.getElementById("cassette-canvas").addEventListener("dblclick", doToggleFullscreen);

  window.addEventListener("resize", () => {
    updateResponsiveScale();
    invoke("is_fullscreen").then(applyFullscreenUI).catch(() => {});
  });
  updateResponsiveScale();
  invoke("is_fullscreen").then(applyFullscreenUI).catch(() => {});

  // Keyboard shortcuts
  window.addEventListener("keydown", (e) => {
    if (e.code === "F11") {
      e.preventDefault();
      doToggleFullscreen();
      return;
    }
    if (e.code === "Escape" && isFs) {
      e.preventDefault();
      invoke("set_fullscreen", { fullscreen: false }).then(applyFullscreenUI).catch(() => {});
      return;
    }
    if (e.target.tagName === "INPUT") return;
    if (e.code === "Space") {
      e.preventDefault();
      invoke("toggle_pause");
    }
  });

  // Load initial backend state, devices & tracks
  await loadDevices();
  const initSnap = await invoke("get_state");
  if (initSnap && initSnap.output_cfg) {
    document.getElementById("sel-backend").value = initSnap.output_cfg.backend;
    document.getElementById("sel-dsd-mode").value = initSnap.output_cfg.dsd_mode;
    renderDeviceSelect(initSnap.output_cfg.device_id);
  }
  if (initSnap && initSnap.dsp) {
    dspState = {
      ...dspState,
      ...initSnap.dsp,
      hf_restore: { ...dspState.hf_restore, ...(initSnap.dsp.hf_restore || {}) },
      eq: { ...dspState.eq, ...(initSnap.dsp.eq || {}) },
    };
  }
  if (initSnap && initSnap.tube) {
    tubeState = { ...tubeState, ...initSnap.tube };
  }
  if (initSnap && initSnap.tube_status) {
    latestTubeStatus = initSnap.tube_status;
  }
  syncDspControlsUI();
  await refreshTubeModels();
  await loadTracks();

  setInterval(pollSnapshot, 50);
  requestAnimationFrame(drawCassette);
}

window.addEventListener("DOMContentLoaded", bootstrap);
