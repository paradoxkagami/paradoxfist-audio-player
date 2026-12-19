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

let dspState = {
  direct_source: false,
  vinyl_enabled: false,
  vinyl_mode: "Standard",
  eq: {
    enabled: false,
    gains_db: [0, 0, 0, 0, 0, 0, 0, 0, 0, 0],
    auto_preamp: true,
  },
  volume: 1.0,
};

let latestSnapshot = null;
let cassetteAngle = 0;
let lastCoverRev = 0;
let currentCoverUri = null;

// External NW-WM1 + Sony Walkman Cassette skin cache (loaded from skins/wm1/)
let skinInfo = { available: false, icons: {}, cassette_shells: [], reel_frame_count: 0 };
let selectedCassetteOverride = "auto";
const shellImageCache = {};
const reelFramesCache = {}; // { metal_master: Image[], other: Image[], chf: Image[] }
let reelFrameFloat = 0;

const CASSETTE_LABELS = {
  auto: "自动 (按音质)",
  metal_master: "METAL MASTER",
  metal: "METAL",
  ucx_s: "UCX-S",
  ucx: "UCX",
  duad: "DUAD",
  jhf: "JHF",
  ahf: "AHF",
  bhf: "BHF",
  chf: "CHF",
};

function pickCassetteShellName(track) {
  if (selectedCassetteOverride !== "auto") return selectedCassetteOverride;
  if (!track) return "metal_master";
  if (track.is_dsd) return "metal_master";
  if (track.sample_rate >= 176400) return "metal";
  if (track.sample_rate >= 88200) return "ucx_s";
  if (track.bits_per_sample >= 24) return "ucx";
  if (["FLAC", "WAV", "ALAC", "AIFF"].includes(track.codec)) return "duad";
  if (track.bitrate_kbps >= 256) return "jhf";
  if (track.bitrate_kbps >= 192) return "ahf";
  if (track.bitrate_kbps >= 128) return "bhf";
  return "chf";
}

function reelTypeForShell(shellName) {
  if (shellName === "metal_master") return "metal_master";
  if (shellName === "chf") return "chf";
  return "other";
}

function loadImageFromUri(uri) {
  return new Promise((resolve) => {
    const img = new Image();
    img.onload = () => resolve(img);
    img.onerror = () => resolve(null);
    img.src = uri;
  });
}

async function ensureCassetteShellLoaded(shellName) {
  if (!skinInfo.available || !skinInfo.cassette_shells.includes(shellName)) return null;
  if (shellImageCache[shellName] !== undefined) return shellImageCache[shellName];
  shellImageCache[shellName] = null; // mark loading
  const uri = await invoke("get_skin_asset", { relPath: `cassette/${shellName}.jpg` });
  if (uri) {
    shellImageCache[shellName] = await loadImageFromUri(uri);
  }
  return shellImageCache[shellName];
}

async function ensureReelFramesLoaded(reelType) {
  if (!skinInfo.available || skinInfo.reel_frame_count <= 0) return null;
  if (reelFramesCache[reelType] !== undefined) return reelFramesCache[reelType];
  reelFramesCache[reelType] = []; // mark loading
  const loaded = [];
  for (let i = 0; i < skinInfo.reel_frame_count; i++) {
    const num = String(i).padStart(2, "0");
    const uri = await invoke("get_skin_asset", { relPath: `reels/${reelType}/${num}.jpg` });
    if (uri) {
      const img = await loadImageFromUri(uri);
      if (img) loaded.push(img);
    }
  }
  reelFramesCache[reelType] = loaded;
  return loaded;
}

function setButtonSkinIcon(btnId, src, alt) {
  const btn = document.getElementById(btnId);
  if (!btn || !src) return;
  btn.textContent = "";
  const img = document.createElement("img");
  img.className = "skin-btn-icon";
  img.src = src;
  img.alt = alt;
  btn.appendChild(img);
}

async function loadSkinPack() {
  try {
    skinInfo = await invoke("get_skin_info");
    if (!skinInfo.available) return;

    // Apply NW-WM1 Vinyl Processor illustration
    if (skinInfo.icons.vinyl_banner) {
      const vImg = document.getElementById("vinyl-banner-img");
      vImg.src = skinInfo.icons.vinyl_banner;
      vImg.style.display = "block";
    }
    // Apply NW-WM1 transport icons safely via DOM nodes (no innerHTML string concatenation)
    setButtonSkinIcon("btn-prev", skinInfo.icons.btn_prev, "Prev");
    setButtonSkinIcon("btn-next", skinInfo.icons.btn_next, "Next");
    setButtonSkinIcon("btn-shuffle", skinInfo.icons.btn_shuffle, "Shuffle");
    setButtonSkinIcon("btn-repeat", skinInfo.icons.btn_repeat_all, "Repeat");

    // Build Sony 9-shell cassette selector bar
    const picker = document.getElementById("cassette-picker");
    picker.innerHTML = "";
    const choices = ["auto", ...skinInfo.cassette_shells];
    choices.forEach((key) => {
      const btn = document.createElement("button");
      btn.className = "cassette-chip" + (key === selectedCassetteOverride ? " active" : "");
      btn.textContent = CASSETTE_LABELS[key] || key.toUpperCase();
      btn.addEventListener("click", () => {
        selectedCassetteOverride = key;
        picker.querySelectorAll(".cassette-chip").forEach((b) => b.classList.remove("active"));
        btn.classList.add("active");
        const targetShell = pickCassetteShellName(latestSnapshot?.track);
        ensureCassetteShellLoaded(targetShell);
        ensureReelFramesLoaded(reelTypeForShell(targetShell));
      });
      picker.appendChild(btn);
    });

    // Preload Metal Master shell & reel frames in background for instant cassette view
    ensureCassetteShellLoaded("metal_master");
    ensureReelFramesLoaded("metal_master");
  } catch (e) {
    console.warn("loadSkinPack skipped:", e);
  }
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
  wrap.innerHTML = "";
  EQ_LABELS.forEach((label, idx) => {
    const col = document.createElement("div");
    col.className = "eq-col";
    col.innerHTML = `
      <span class="eq-val" id="eq-val-${idx}">0.0</span>
      <input type="range" min="-10" max="10" step="0.5" value="0" data-band="${idx}" />
      <span class="eq-freq">${label}</span>
    `;
    const input = col.querySelector("input");
    input.addEventListener("input", () => {
      const val = parseFloat(input.value);
      dspState.eq.gains_db[idx] = val;
      document.getElementById(`eq-val-${idx}`).textContent = (val > 0 ? "+" : "") + val.toFixed(1);
      pushDspSettings();
    });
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

function syncDspControlsUI() {
  document.getElementById("chk-direct").checked = dspState.direct_source;
  document.getElementById("chk-vinyl").checked = dspState.vinyl_enabled;
  document.getElementById("chk-eq").checked = dspState.eq.enabled;
  document.getElementById("chk-auto-preamp").checked = dspState.eq.auto_preamp;

  document.querySelectorAll("#vinyl-modes .mode-card").forEach((btn) => {
    btn.classList.toggle("active", btn.dataset.mode === dspState.vinyl_mode);
  });

  const qDirect = document.getElementById("quick-direct");
  qDirect.classList.toggle("on", dspState.direct_source);
  qDirect.textContent = dspState.direct_source ? "源码直通 ON" : "源码直通 OFF";

  const qVinyl = document.getElementById("quick-vinyl");
  const vinylActive = dspState.vinyl_enabled && !dspState.direct_source;
  qVinyl.classList.toggle("on", vinylActive);
  qVinyl.textContent = vinylActive ? `黑胶 · ${dspState.vinyl_mode}` : "黑胶处理器 OFF";

  const qEq = document.getElementById("quick-eq");
  const eqActive = dspState.eq.enabled && !dspState.direct_source;
  qEq.classList.toggle("on", eqActive);
  qEq.textContent = eqActive ? "10段 EQ ON" : "10段 EQ OFF";

  const volSlider = document.getElementById("vol-slider");
  volSlider.disabled = dspState.direct_source;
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
  sel.innerHTML = "";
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
    const topping = matching.find((d) => d.name.toUpperCase().includes("TOPPING"));
    if (topping) sel.value = topping.id;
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
  const hrCount = filteredTracks.filter((t) => t.is_hires && !t.is_dsd).length;
  stats.textContent = `${filteredTracks.length} 首曲目 · ${hrCount} Hi-Res · ${dsdCount} DSD`;

  const list = document.getElementById("track-list");
  if (filteredTracks.length === 0) {
    list.innerHTML = `<div class="empty-hint">暂无匹配曲目<br />点击右上角 <b>+ 导入音乐目录</b> 开始扫描</div>`;
    return;
  }
  const frag = document.createDocumentFragment();
  filteredTracks.forEach((t) => {
    const row = document.createElement("div");
    row.className = "track-item" + (t.path === currentTrackPath ? " active" : "");
    const badgeClass = t.is_dsd ? "dsd" : t.is_hires ? "hires" : "std";
    const badgeText = t.is_dsd
      ? `DSD ${(t.sample_rate / 1_000_000).toFixed(1)}M`
      : `${t.codec} ${Math.round(t.sample_rate / 1000)}k/${t.bits_per_sample}b`;
    row.innerHTML = `
      <div class="track-main">
        <div class="track-title"></div>
        <div class="track-sub"></div>
      </div>
      <div class="track-right">
        <span class="fmt-badge ${badgeClass}">${badgeText}</span>
        <span class="track-dur">${fmtTime(t.duration_ms)}</span>
      </div>
    `;
    row.querySelector(".track-title").textContent = t.title;
    row.querySelector(".track-sub").textContent = `${t.artist} · ${t.album}`;
    row.addEventListener("click", () => playTrackByPath(t.path));
    frag.appendChild(row);
  });
  list.innerHTML = "";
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

    // Update Cover / Meta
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
      if (snap.track.is_hires) {
        if (skinInfo.available && skinInfo.icons.hr_mark) {
          const hrImg = document.createElement("img");
          hrImg.className = "hr-mark-img";
          hrImg.src = skinInfo.icons.hr_mark;
          hrImg.alt = "Hi-Res AUDIO";
          badgesEl.appendChild(hrImg);
        } else {
          const sp = document.createElement("span");
          sp.className = "hr-logo";
          sp.textContent = "Hi-Res AUDIO";
          badgesEl.appendChild(sp);
        }
      }
      if (snap.track.is_dsd) {
        const sp = document.createElement("span");
        sp.className = "hr-logo";
        sp.textContent = "DSD DIRECT";
        badgesEl.appendChild(sp);
      }
    }

    const coverSrc = currentCoverUri || (skinInfo.available ? skinInfo.icons.default_cover : null);
    if (coverSrc) {
      if (coverImg.src !== coverSrc) coverImg.src = coverSrc;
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

// 60fps HTML5 Canvas Walkman Cassette Tape Renderer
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
        : 0.25;

    if (playing) {
      cassetteAngle -= 0.035;
      reelFrameFloat += 0.32;
    }

    // Authentic Sony Walkman photographic cassette rendering when skins/wm1/ is loaded
    const shellName = pickCassetteShellName(track);
    if (skinInfo.available && skinInfo.cassette_shells.includes(shellName)) {
      const shellImg = shellImageCache[shellName];
      if (shellImg === undefined) {
        ensureCassetteShellLoaded(shellName);
      }
      const rType = reelTypeForShell(shellName);
      const rFrames = reelFramesCache[rType];
      if (rFrames === undefined) {
        ensureReelFramesLoaded(rType);
      }
      if (shellImg) {
        ctx.clearRect(0, 0, W, H);
        ctx.save();
        // Rotate Sony's 720x1280 portrait cassette 90 deg CW -> upright 1280x720 landscape deck
        ctx.translate(W, 0);
        ctx.rotate(Math.PI / 2);
        const sx = H / 720;
        const sy = W / 1280;
        ctx.scale(sx, sy);
        ctx.drawImage(shellImg, 0, 0, 720, 1280);
        // Composite Sony's exact spinning reel strip at CassetteTapeAxis.FRAME = (240, 286, 175, 792)
        if (rFrames && rFrames.length > 0) {
          const fIdx = Math.floor(reelFrameFloat) % rFrames.length;
          ctx.drawImage(rFrames[fIdx], 240, 286, 175, 792);
        }
        ctx.restore();
        requestAnimationFrame(drawCassette);
        return;
      }
    }

    // Fallback: procedural obsidian-gold cassette when skins/wm1/ is absent
    // Draw in 768x432 logical space scaled cleanly to canvas backing resolution (1280x720)
    const LW = 768;
    const LH = 432;
    const isDsd = track && track.is_dsd;
    const isHires = track && track.is_hires;
    ctx.clearRect(0, 0, W, H);
    ctx.save();
    ctx.scale(W / LW, H / LH);

    const shellGrad = ctx.createLinearGradient(0, 0, LW, LH);
    if (isDsd) {
      shellGrad.addColorStop(0, "#322710");
      shellGrad.addColorStop(0.5, "#19150c");
      shellGrad.addColorStop(1, "#3c2f12");
    } else if (isHires) {
      shellGrad.addColorStop(0, "#1c1d24");
      shellGrad.addColorStop(0.5, "#101016");
      shellGrad.addColorStop(1, "#252117");
    } else {
      shellGrad.addColorStop(0, "#1d1e24");
      shellGrad.addColorStop(1, "#111217");
    }

    // Outer cassette body
    roundRect(ctx, 20, 20, LW - 40, LH - 40, 22);
    ctx.fillStyle = shellGrad;
    ctx.fill();
    ctx.lineWidth = 2;
    ctx.strokeStyle = isDsd || isHires ? "#d4af37" : "#444655";
    ctx.stroke();

    // Corner screws
    [[48, 48], [LW - 48, 48], [48, LH - 48], [LW - 48, LH - 48]].forEach(([sx, sy]) => {
      ctx.beginPath();
      ctx.arc(sx, sy, 8, 0, Math.PI * 2);
      ctx.fillStyle = "#2b2b34";
      ctx.fill();
      ctx.strokeStyle = "#555";
      ctx.lineWidth = 1;
      ctx.stroke();
      ctx.beginPath();
      ctx.moveTo(sx - 4, sy);
      ctx.lineTo(sx + 4, sy);
      ctx.stroke();
    });

    // Top Sticker Label
    roundRect(ctx, 64, 52, LW - 128, 250, 12);
    ctx.fillStyle = isDsd ? "#161209" : "#14141b";
    ctx.fill();
    ctx.lineWidth = 1.5;
    ctx.strokeStyle = "rgba(212,175,55,0.45)";
    ctx.stroke();

    // Gold top header band on sticker
    ctx.fillStyle = isDsd ? "#d4af37" : isHires ? "#b89328" : "#3a3d4d";
    ctx.fillRect(65, 53, LW - 130, 38);

    ctx.fillStyle = isDsd || isHires ? "#0b0b0e" : "#f0f0f5";
    ctx.font = "bold 16px 'Segoe UI', sans-serif";
    ctx.fillText(
      isDsd ? "METAL MASTER · DSD DIRECT" : isHires ? "WALKMAN UX-PRO · HI-RES" : "WALKMAN HF-S · PCM",
      86,
      78
    );
    ctx.font = "bold 14px 'Segoe UI', sans-serif";
    ctx.textAlign = "right";
    ctx.fillText("NW-WM1", LW - 86, 78);
    ctx.textAlign = "left";

    // Track title printed on label
    ctx.fillStyle = "#f2d57e";
    ctx.font = "600 17px 'Microsoft YaHei UI', sans-serif";
    const labelTitle = track ? track.title.slice(0, 38) : "INSERT HI-RES AUDIO";
    ctx.fillText(labelTitle, 86, 120);

    // Center transparent window
    roundRect(ctx, 130, 140, LW - 260, 136, 16);
    ctx.fillStyle = "#08080b";
    ctx.fill();
    ctx.strokeStyle = "rgba(212,175,55,0.35)";
    ctx.lineWidth = 1.5;
    ctx.stroke();

    // Tape reels (left shrinks, right grows as progress moves 0->1)
    const leftX = 248;
    const rightX = LW - 248;
    const reelY = 208;
    const leftTapeR = 36 + (1 - progress) * 24;
    const rightTapeR = 36 + progress * 24;

    drawTapePack(ctx, leftX, reelY, leftTapeR);
    drawTapePack(ctx, rightX, reelY, rightTapeR);
    drawReelHub(ctx, leftX, reelY, cassetteAngle);
    drawReelHub(ctx, rightX, reelY, cassetteAngle);

    // Center level bridge & scale marks
    ctx.fillStyle = "rgba(212,175,55,0.5)";
    for (let i = 0; i <= 10; i++) {
      const tx = 315 + i * 13;
      ctx.fillRect(tx, 204, 2, i % 5 === 0 ? 12 : 7);
    }

    // Bottom trapezoid tape head opening
    ctx.beginPath();
    ctx.moveTo(180, LH - 22);
    ctx.lineTo(212, LH - 88);
    ctx.lineTo(LW - 212, LH - 88);
    ctx.lineTo(LW - 180, LH - 22);
    ctx.closePath();
    ctx.fillStyle = "#0d0d12";
    ctx.fill();
    ctx.strokeStyle = "rgba(212,175,55,0.4)";
    ctx.lineWidth = 1.5;
    ctx.stroke();

    // Capstan holes
    [255, LW - 255].forEach((cx) => {
      ctx.beginPath();
      ctx.arc(cx, LH - 52, 11, 0, Math.PI * 2);
      ctx.fillStyle = "#050507";
      ctx.fill();
      ctx.strokeStyle = "#444";
      ctx.stroke();
    });
    ctx.restore();
  }
  requestAnimationFrame(drawCassette);
}

function drawTapePack(ctx, cx, cy, r) {
  ctx.beginPath();
  ctx.arc(cx, cy, r, 0, Math.PI * 2);
  ctx.fillStyle = "#221b12";
  ctx.fill();
  ctx.strokeStyle = "rgba(212,175,55,0.22)";
  ctx.lineWidth = 1;
  ctx.stroke();
}

function drawReelHub(ctx, cx, cy, angle) {
  ctx.save();
  ctx.translate(cx, cy);
  ctx.rotate(angle);
  ctx.beginPath();
  ctx.arc(0, 0, 26, 0, Math.PI * 2);
  ctx.fillStyle = "#121218";
  ctx.fill();
  ctx.strokeStyle = "#d4af37";
  ctx.lineWidth = 2;
  ctx.stroke();

  // 6 spokes
  for (let i = 0; i < 6; i++) {
    const a = (i * Math.PI) / 3;
    ctx.beginPath();
    ctx.moveTo(Math.cos(a) * 12, Math.sin(a) * 12);
    ctx.lineTo(Math.cos(a) * 24, Math.sin(a) * 24);
    ctx.strokeStyle = "#f2d57e";
    ctx.lineWidth = 3;
    ctx.stroke();
  }
  ctx.beginPath();
  ctx.arc(0, 0, 10, 0, Math.PI * 2);
  ctx.fillStyle = "#08080b";
  ctx.fill();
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

  // Sound settings card controls
  document.getElementById("chk-direct").addEventListener("change", (e) => {
    dspState.direct_source = e.target.checked;
    pushDspSettings();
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

  // Load optional external NW-WM1 + Sony Cassette skin assets
  await loadSkinPack();

  // Load initial backend state, devices & tracks
  await loadDevices();
  const initSnap = await invoke("get_state");
  if (initSnap && initSnap.output_cfg) {
    document.getElementById("sel-backend").value = initSnap.output_cfg.backend;
    document.getElementById("sel-dsd-mode").value = initSnap.output_cfg.dsd_mode;
    renderDeviceSelect(initSnap.output_cfg.device_id);
  }
  syncDspControlsUI();
  await loadTracks();

  setInterval(pollSnapshot, 50);
  requestAnimationFrame(drawCassette);
}

window.addEventListener("DOMContentLoaded", bootstrap);
