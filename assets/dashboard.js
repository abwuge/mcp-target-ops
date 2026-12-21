"use strict";

const $ = (id) => document.getElementById(id);
const fmtTime = new Intl.DateTimeFormat("zh-CN", {
  month: "2-digit", day: "2-digit", hour: "2-digit", minute: "2-digit", second: "2-digit", hour12: false,
});
const fmtShortTime = new Intl.DateTimeFormat("zh-CN", {
  month: "2-digit", day: "2-digit", hour: "2-digit", minute: "2-digit", hour12: false,
});
const nf = new Intl.NumberFormat("zh-CN");
const ALLOWED_HOURS = new Set([1, 24, 168, 720]);

const app = {
  hours: 24, session: null, client: "", target: "", tool: "", status: "", search: "",
  calls: [], nextBefore: null, data: null,
  knownClients: new Set(), knownTargets: new Set(), knownTools: new Set(),
  loading: false, requestSeq: 0, pagesLoaded: 1, queuedReload: null, detailSeq: 0,
  activeCallId: null, pendingCallId: null, lastTriggerEl: null,
};

function node(tag, className, text) {
  const n = document.createElement(tag);
  if (className) n.className = className;
  if (text !== undefined && text !== null) n.textContent = String(text);
  return n;
}
function prettyDuration(ms) {
  return ms === null || ms === undefined ? "—" :
    ms < 10 ? `${ms.toFixed(2)} ms` : ms < 1000 ? `${ms.toFixed(1)} ms` : `${(ms / 1000).toFixed(2)} s`;
}
function prettyTime(ms) { return ms ? fmtTime.format(new Date(ms)) : "—"; }
function empty(container, message) { container.replaceChildren(node("div", "muted", message)); }

async function copyText(text) {
  if (navigator.clipboard && typeof navigator.clipboard.writeText === "function") {
    await navigator.clipboard.writeText(text);
    return;
  }
  const ta = document.createElement("textarea");
  ta.value = text;
  ta.setAttribute("readonly", "");
  ta.style.position = "fixed";
  ta.style.opacity = "0";
  document.body.append(ta);
  ta.select();
  const ok = document.execCommand("copy");
  ta.remove();
  if (!ok) throw new Error("copy failed");
}

function buildUrl(callIdOverride) {
  const params = new URLSearchParams();
  if (app.hours !== 24) params.set("hours", String(app.hours));
  if (app.session?.key) params.set("session", app.session.key);
  if (app.client) params.set("client", app.client);
  if (app.target) params.set("target", app.target);
  if (app.tool) params.set("tool", app.tool);
  if (app.status) params.set("status", app.status);
  if (app.search) params.set("search", app.search);
  const callId = callIdOverride !== undefined ? callIdOverride : (app.activeCallId ?? app.pendingCallId);
  if (callId) params.set("call", String(callId));
  const query = params.toString();
  return `${window.location.pathname}${query ? `?${query}` : ""}${window.location.hash || ""}`;
}

function syncUrl() {
  const next = buildUrl();
  const current = `${window.location.pathname}${window.location.search}${window.location.hash || ""}`;
  if (next !== current) {
    window.history.replaceState(null, "", next);
  }
}

function readStateFromUrl() {
  const params = new URLSearchParams(window.location.search);
  const rawHours = Number(params.get("hours"));
  if (ALLOWED_HOURS.has(rawHours)) {
    app.hours = rawHours;
    $("hours").value = String(rawHours);
  }
  const sessionKey = (params.get("session") || "").trim();
  if (sessionKey) {
    app.session = { key: sessionKey, grouping: null, session_id: null };
  }
  app.client = (params.get("client") || "").trim();
  app.target = (params.get("target") || "").trim();
  app.tool = (params.get("tool") || "").trim();
  const status = (params.get("status") || "").trim();
  if (status === "ok" || status === "error") {
    app.status = status;
    $("statusFilter").value = status;
  }
  const search = (params.get("search") || "").trim();
  if (search) {
    app.search = search;
    $("search").value = search;
  }
  const rawCall = (params.get("call") || "").trim();
  if (/^\d+$/.test(rawCall)) {
    const id = Number(rawCall);
    if (Number.isSafeInteger(id) && id > 0) {
      app.pendingCallId = id;
    }
  }
  syncErrorMetricState();
  syncUrl();
}

function syncErrorMetricState() {
  const card = $("errorMetricCard");
  if (!card) return;
  const active = app.status === "error";
  card.classList.toggle("active", active);
  card.setAttribute("aria-pressed", String(active));
  $("errorFilterHint").textContent = active ? "已筛选失败" : "仅看失败";
}

function renderSummary(data) {
  const s = data.summary;
  $("metricCalls").textContent = nf.format(s.count);
  $("metricClients").textContent = nf.format(s.clients);
  $("metricError").textContent = s.count ? `${(s.errors * 100 / s.count).toFixed(1)}%` : "0%";
  $("metricError").style.color = s.errors ? "var(--danger)" : "";
  $("errorDetail").textContent = `${nf.format(s.errors)} 次失败`;
  $("metricLatency").textContent = prettyDuration(s.p95_ms);
  $("avgDetail").textContent = `平均 ${prettyDuration(s.avg_ms)}`;
  $("chartWindow").textContent = $("hours").selectedOptions[0].textContent;
  syncErrorMetricState();
}

function renderTrend(data) {
  const container = $("trendChart");
  container.replaceChildren();
  const interval = data.window_hours <= 24 ? 1 : data.window_hours <= 168 ? 6 : 24;
  const count = Math.ceil(data.window_hours / interval);
  const end = Math.floor(Math.floor(Date.now() / 3600000) / interval) * interval;
  const first = end - (count - 1) * interval;
  const buckets = new Map();
  data.trend.forEach((v) => {
    const start = Math.floor(v.hour / interval) * interval;
    const old = buckets.get(start) || { count: 0, errors: 0 };
    old.count += v.count; old.errors += v.errors;
    buckets.set(start, old);
  });
  const max = Math.max(1, ...Array.from(buckets.values(), (v) => v.count));
  for (let i = 0; i < count; i++) {
    const slot = first + i * interval;
    const value = buckets.get(slot) || { count: 0, errors: 0 };
    const bar = node("div", "chart-bar");
    bar.style.height = `${value.count ? Math.max(3, value.count / max * 100) : 1}%`;
    if (!value.count) bar.style.opacity = ".13";
    const errors = node("div", "chart-errors");
    errors.style.height = value.count ? `${100 * value.errors / value.count}%` : "0";
    bar.append(errors);
    bar.title = `${fmtShortTime.format(new Date(slot * 3600000))} · ${value.count} 请求 · ${value.errors} 失败`;
    container.append(bar);
  }
  $("chartStart").textContent = fmtShortTime.format(new Date(first * 3600000));
  $("chartEnd").textContent = fmtShortTime.format(new Date((end + interval) * 3600000));
}

function renderTopTools(data) {
  const container = $("toolsChart");
  container.replaceChildren();
  if (!data.top_tools.length) return empty(container, "当前筛选范围暂无工具调用");
  const max = data.top_tools[0].count || 1;
  data.top_tools.slice(0, 7).forEach((tool) => {
    const row = node("button", "tool-row tool-row-action");
    row.type = "button";
    const selected = app.tool === tool.name;
    row.classList.toggle("selected", selected);
    row.setAttribute("aria-pressed", String(selected));
    row.setAttribute(
      "aria-label",
      selected
        ? `取消筛选工具 ${tool.name}`
        : `筛选工具 ${tool.name}（${tool.count} 次，${tool.errors} 次失败）`
    );
    const info = node("span", "tool-row-info");
    const head = node("span", "tool-row-head");
    head.append(node("span", "tool-label", tool.name));
    const track = node("span", "tool-track");
    const fill = node("span", "tool-fill");
    fill.style.width = `${100 * tool.count / max}%`;
    track.append(fill);
    info.append(head, track);
    row.append(info, node("span", "tool-count", nf.format(tool.count)));
    row.title = selected
      ? `${tool.name} · 点击取消筛选`
      : `${tool.name} · ${tool.count} 次 · ${tool.errors} 次失败（点击筛选）`;
    row.addEventListener("click", () => {
      app.tool = app.tool === tool.name ? "" : tool.name;
      $("toolFilter").value = app.tool;
      syncUrl();
      refresh();
    });
    container.append(row);
  });
}

function setOptions(id, options, placeholder, selected) {
  const select = $(id);
  const values = [...options].filter(Boolean).sort((a, b) => a.localeCompare(b));
  select.replaceChildren(new Option(placeholder, ""));
  values.forEach((value) => select.add(new Option(value, value)));
  if (selected && !values.includes(selected)) select.add(new Option(selected, selected));
  select.value = selected;
}

function updateOptionCatalog(data) {
  data.sessions.forEach((s) => app.knownClients.add(s.client));
  (data.top_targets || []).forEach((target) => app.knownTargets.add(target.name));
  data.top_tools.forEach((tool) => app.knownTools.add(tool.name));
  data.calls.forEach((call) => {
    app.knownTools.add(call.name);
    if (call.target) app.knownTargets.add(call.target);
  });
  setOptions("clientFilter", app.knownClients, "全部客户端", app.client);
  setOptions("targetFilter", app.knownTargets, "全部目标", app.target);
  setOptions("toolFilter", app.knownTools, "全部工具", app.tool);
  $("statusFilter").value = app.status;
}

function filterSession(session) {
  app.session = app.session?.key === session?.key ? null : session;
  syncUrl();
  refresh();
}

function toggleTargetFilter(targetName) {
  app.target = app.target === targetName ? "" : targetName;
  if (app.target) app.knownTargets.add(app.target);
  setOptions("targetFilter", app.knownTargets, "全部目标", app.target);
  syncUrl();
  refresh();
}

function sessionLabel(session) {
  const suffix = session.session_id?.slice(-8);
  if (session.grouping === "conversation" && suffix) return `对话 ${suffix}`;
  if (session.grouping === "mcp_session" && suffix) return `MCP 会话 ${suffix}`;
  if (!session.grouping && session.key) return `对话 ${session.key.slice(-8)}`;
  return "无对话标识";
}

function sessionButton(session, sidebar) {
  const btn = node("button", sidebar ? "sidebar-session" : "session-card");
  btn.type = "button";
  const selected = app.session?.key === session.key;
  btn.classList.toggle("selected", selected);
  btn.setAttribute("aria-pressed", String(selected));
  const title = `${sessionLabel(session)} · ${session.client}`;
  btn.title = session.session_id ? `${title} (${session.session_id})` : title;
  const count = `${nf.format(session.count)} 次调用`;
  if (sidebar) {
    btn.append(node("div", "session-title", title), node("div", "session-meta", count));
  } else {
    const head = node("div", "session-card-head");
    head.append(node("span", "session-client", title));
    const bottom = node("div", "session-card-bottom");
    bottom.append(node("span", "", count),
      node("span", "", fmtShortTime.format(new Date(session.last_call_ms))));
    btn.append(head, bottom);
  }
  btn.addEventListener("click", () => {
    filterSession(session);
    $("calls").scrollIntoView({ behavior: "smooth" });
  });
  return btn;
}

function renderSessions(data) {
  const sidebar = $("sessionList"), grid = $("sessionGrid");
  $("clearSession").hidden = !app.session;
  sidebar.replaceChildren(); grid.replaceChildren();
  if (!data.sessions.length) {
    empty(sidebar, "暂无对话");
    empty(grid, "暂无调用记录");
    return;
  }
  data.sessions.forEach((session) => sidebar.append(sessionButton(session, true)));
  data.sessions.forEach((session) => grid.append(sessionButton(session, false)));
}

function showActiveFilters() {
  const el = $("activeFilters");
  el.replaceChildren();
  const chips = [];
  if (app.session) {
    chips.push({
      label: `对话: ${sessionLabel(app.session)}`,
      clear: () => { app.session = null; },
    });
  }
  if (app.client) {
    chips.push({
      label: `客户端: ${app.client}`,
      clear: () => { app.client = ""; $("clientFilter").value = ""; },
    });
  }
  if (app.target) {
    chips.push({
      label: `目标: ${app.target}`,
      clear: () => { app.target = ""; $("targetFilter").value = ""; },
    });
  }
  if (app.tool) {
    chips.push({
      label: `工具: ${app.tool}`,
      clear: () => { app.tool = ""; $("toolFilter").value = ""; },
    });
  }
  if (app.status) {
    chips.push({
      label: `状态: ${app.status === "error" ? "失败" : "成功"}`,
      clear: () => { app.status = ""; $("statusFilter").value = ""; syncErrorMetricState(); },
    });
  }
  if (app.search) {
    chips.push({
      label: `搜索: ${app.search}`,
      clear: () => { app.search = ""; $("search").value = ""; },
    });
  }
  el.hidden = !chips.length;
  chips.forEach((item) => {
    const chip = node("span", "filter-chip");
    const label = node("span", "filter-chip-label", item.label);
    label.title = item.label;
    const remove = node("button", "filter-chip-remove", "×");
    remove.type = "button";
    remove.setAttribute("aria-label", `移除 ${item.label} 筛选`);
    remove.title = `移除 ${item.label}`;
    remove.addEventListener("click", () => {
      item.clear();
      syncUrl();
      refresh();
    });
    chip.append(label, remove);
    el.append(chip);
  });
}

function syncActiveRowAndNav(scrollActive = false) {
  const rows = $("callsTable").querySelectorAll("tr[data-call-id]");
  let activeRow = null;
  rows.forEach((tr) => {
    const isActive = app.activeCallId !== null && Number(tr.dataset.callId) === app.activeCallId;
    tr.classList.toggle("active-row", isActive);
    if (isActive) {
      tr.setAttribute("aria-current", "true");
      activeRow = tr;
    } else {
      tr.removeAttribute("aria-current");
    }
  });
  const idx = app.activeCallId !== null ? app.calls.findIndex((c) => c.id === app.activeCallId) : -1;
  const pos = $("drawerPos");
  const prev = $("prevCall");
  const next = $("nextCall");
  if (idx >= 0) {
    pos.textContent = `${idx + 1} / ${app.calls.length}`;
    pos.hidden = false;
    prev.disabled = idx <= 0;
    next.disabled = idx >= app.calls.length - 1;
    if (scrollActive && activeRow) {
      activeRow.scrollIntoView({ block: "nearest" });
    }
  } else {
    pos.hidden = true;
    prev.disabled = true;
    next.disabled = true;
  }
}

function renderCalls() {
  const body = $("callsTable");
  body.replaceChildren();
  showActiveFilters();
  if (!app.calls.length) {
    const tr = node("tr");
    const td = node("td", "empty-cell", "该筛选范围内没有调用记录");
    td.colSpan = 8;
    tr.append(td);
    body.append(tr);
  }
  app.calls.forEach((call) => {
    const tr = node("tr");
    tr.dataset.callId = String(call.id);
    const time = node("td", "time-cell", prettyTime(call.started_ms));
    const client = node("td");
    client.append(node("div", "client-cell", call.client));
    if (call.session_id) {
      const session = node("div", "mini-session", sessionLabel(call));
      session.title = call.session_id;
      client.append(session);
    }
    const method = node("td", "tool-cell", call.name);
    const operation = node("td", "command-cell");
    let preview = call.command_preview || "—";
    if (preview.startsWith(call.name + " ")) preview = preview.slice(call.name.length + 1).replace(/^path=/, "");
    const commandPreview = node("div",
      call.command_preview ? "command-preview" : "command-fallback", preview);
    operation.title = preview;
    operation.append(commandPreview);
    if (call.cwd) operation.append(node("div", "command-cwd", call.cwd));
    const target = node("td");
    if (call.target) {
      const pill = node("button", "target-pill target-pill-btn", call.target);
      pill.type = "button";
      const isTargetActive = app.target === call.target;
      pill.classList.toggle("active", isTargetActive);
      pill.setAttribute("aria-pressed", String(isTargetActive));
      pill.setAttribute(
        "aria-label",
        isTargetActive ? `取消筛选目标 ${call.target}` : `筛选目标 ${call.target}`
      );
      pill.title = isTargetActive ? `点击取消筛选目标 ${call.target}` : `点击筛选目标 ${call.target}`;
      pill.addEventListener("click", (e) => {
        e.stopPropagation();
        toggleTargetFilter(call.target);
      });
      pill.addEventListener("keydown", (e) => {
        if (e.key === "Enter" || e.key === " ") e.stopPropagation();
      });
      target.append(pill);
    } else {
      target.append(node("span", "muted", "—"));
    }
    const duration = node("td", "duration-cell", prettyDuration(call.duration_ms));
    const status = node("td");
    status.append(node("span", `status-pill ${call.status}`, call.status === "ok" ? "成功" : "失败"));
    tr.append(time, client, method, operation, target, duration, status, node("td", "more-glyph", "›"));
    tr.tabIndex = 0;
    tr.setAttribute("aria-label", `查看 ${call.name} 调用详情`);
    tr.addEventListener("click", () => showCall(call, { triggerEl: tr }));
    tr.addEventListener("keydown", (e) => {
      if (e.key === "Enter" && e.target === tr) showCall(call, { triggerEl: tr });
    });
    body.append(tr);
  });
  const total = app.data?.summary?.count ?? app.calls.length;
  $("listCount").textContent = `${nf.format(app.calls.length)} / ${nf.format(total)} 条`;
  $("loadMore").hidden = app.nextBefore === null;
  $("loadMore").disabled = app.loading;
  const noCalls = !app.calls.length;
  $("exportCsv").disabled = noCalls;
  $("exportJson").disabled = noCalls;
  syncActiveRowAndNav(false);
}

function renderDrawerQuickActions(call) {
  const bar = $("drawerQuickActions");
  bar.replaceChildren();

  const copyLinkBtn = node("button", "drawer-action-btn", "复制详情链接");
  copyLinkBtn.type = "button";
  let resetTimer = null;
  copyLinkBtn.addEventListener("click", async () => {
    clearTimeout(resetTimer);
    const shareUrl = new URL(buildUrl(call.id), window.location.href).href;
    try {
      await copyText(shareUrl);
      copyLinkBtn.textContent = "已复制链接";
    } catch (_) {
      copyLinkBtn.textContent = "复制失败";
    }
    resetTimer = setTimeout(() => {
      copyLinkBtn.textContent = "复制详情链接";
    }, 1600);
  });
  bar.append(copyLinkBtn);

  if (call.target) {
    const targetBtn = node("button", "drawer-action-btn", "仅看此目标");
    targetBtn.type = "button";
    targetBtn.title = `筛选目标 ${call.target}`;
    targetBtn.addEventListener("click", () => {
      app.target = call.target;
      app.knownTargets.add(call.target);
      setOptions("targetFilter", app.knownTargets, "全部目标", app.target);
      closeDrawer({ restoreFocus: false });
      refresh();
      $("calls").scrollIntoView({ behavior: "smooth" });
    });
    bar.append(targetBtn);
  }

  if (call.session_key) {
    const sessionBtn = node("button", "drawer-action-btn", "仅看此对话");
    sessionBtn.type = "button";
    sessionBtn.addEventListener("click", () => {
      const matched = app.data?.sessions?.find((s) => s.key === call.session_key);
      app.session = matched || {
        key: call.session_key,
        grouping: call.grouping || null,
        session_id: call.session_id || null,
      };
      closeDrawer({ restoreFocus: false });
      refresh();
      $("calls").scrollIntoView({ behavior: "smooth" });
    });
    bar.append(sessionBtn);
  }

  if (call.name) {
    const toolBtn = node("button", "drawer-action-btn", "仅看此工具");
    toolBtn.type = "button";
    toolBtn.title = `筛选工具 ${call.name}`;
    toolBtn.addEventListener("click", () => {
      app.tool = call.name;
      app.knownTools.add(call.name);
      setOptions("toolFilter", app.knownTools, "全部工具", app.tool);
      closeDrawer({ restoreFocus: false });
      refresh();
      $("calls").scrollIntoView({ behavior: "smooth" });
    });
    bar.append(toolBtn);
  }

  bar.hidden = false;
}

async function showCall(call, options = {}) {
  const { triggerEl = null, focusClose = true, preloadedDetails = null } = options;
  if (triggerEl) app.lastTriggerEl = triggerEl;
  app.activeCallId = call.id;

  const content = $("drawerContent");
  content.replaceChildren(node("div", "muted small", "加载中…"));
  $("drawerTitle").textContent = DashboardDetail.readableName(call.name);
  const meta = $("drawerMeta");
  meta.replaceChildren();
  const facts = [call.client, call.target, prettyTime(call.started_ms), prettyDuration(call.duration_ms)].filter(Boolean);
  facts.forEach((fact, i) => {
    if (i) meta.append(node("span", "drawer-meta-separator", "·"));
    meta.append(node("span", "", fact));
  });
  meta.append(node("span", "status-pill " + call.status,
    call.status === "ok" ? "成功" : "失败"));
  renderDrawerQuickActions(call);

  $("drawerOverlay").hidden = false;
  $("detailDrawer").classList.add("open");
  $("detailDrawer").setAttribute("aria-hidden", "false");
  syncActiveRowAndNav(true);
  syncUrl();
  if (focusClose) $("closeDrawer").focus();

  const seq = ++app.detailSeq;
  if (preloadedDetails) {
    $("drawerTitle").textContent = DashboardDetail.title(call, preloadedDetails);
    DashboardDetail.render(content, call, preloadedDetails);
    return;
  }
  try {
    const resp = await fetch(`/dashboard/api/call?id=${encodeURIComponent(call.id)}`,
      { credentials: "same-origin", cache: "no-store" });
    if (!resp.ok) throw new Error(resp.status === 401 ? "登录已过期，请重新登录" : "详情加载失败");
    const details = await resp.json();
    if (seq !== app.detailSeq || $("drawerOverlay").hidden) return;
    $("drawerTitle").textContent = DashboardDetail.title(call, details);
    DashboardDetail.render(content, call, details);
  } catch (err) {
    if (seq === app.detailSeq && !$("drawerOverlay").hidden) {
      content.replaceChildren(node("div", "error-bar", err.message));
    }
  }
}

async function openCallById(callId) {
  const existing = app.calls.find((c) => c.id === callId);
  if (existing) {
    const row = $("callsTable").querySelector(`tr[data-call-id="${callId}"]`);
    showCall(existing, { triggerEl: row, focusClose: true });
    return;
  }
  try {
    const resp = await fetch(`/dashboard/api/call?id=${encodeURIComponent(callId)}`,
      { credentials: "same-origin", cache: "no-store" });
    if (!resp.ok) {
      if (resp.status === 401) {
        $("errorBar").textContent = "读取调用详情失败：登录已过期，请重新登录";
        $("errorBar").hidden = false;
      }
      syncUrl();
      return;
    }
    const details = await resp.json();
    const call = {
      id: details.id,
      started_ms: details.started_ms,
      duration_ms: details.duration_ms,
      kind: details.kind,
      name: details.name || "call",
      status: details.status || "ok",
      target: details.target ?? null,
      rpc_error_code: details.rpc_error_code ?? null,
      session_key: details.session_key ?? null,
      grouping: details.grouping ?? null,
      session_id: details.session_id ?? null,
      client: details.client || "Unknown",
    };
    showCall(call, { focusClose: true, preloadedDetails: details });
  } catch (_) {
    syncUrl();
  }
}

function navigateCall(delta) {
  if ($("drawerOverlay").hidden || app.activeCallId === null) return;
  const idx = app.calls.findIndex((c) => c.id === app.activeCallId);
  if (idx < 0) return;
  const targetIdx = idx + delta;
  if (targetIdx < 0 || targetIdx >= app.calls.length) return;
  showCall(app.calls[targetIdx], { focusClose: false });
}

function closeDrawer(options = {}) {
  const { restoreFocus = true } = options;
  const closedId = app.activeCallId;
  const triggerEl = app.lastTriggerEl;
  ++app.detailSeq;
  app.activeCallId = null;
  app.lastTriggerEl = null;
  $("detailDrawer").classList.remove("open");
  $("detailDrawer").setAttribute("aria-hidden", "true");
  $("drawerOverlay").hidden = true;
  $("drawerQuickActions").hidden = true;
  syncActiveRowAndNav(false);
  syncUrl();
  if (restoreFocus) {
    const activeRow = closedId !== null
      ? $("callsTable").querySelector(`tr[data-call-id="${closedId}"]`)
      : null;
    const focusTarget = activeRow || (triggerEl && triggerEl.isConnected ? triggerEl : null);
    if (focusTarget) focusTarget.focus();
  }
}

function exportTimestamp() {
  const d = new Date();
  const pad = (n) => String(n).padStart(2, "0");
  return `${d.getFullYear()}${pad(d.getMonth() + 1)}${pad(d.getDate())}-${pad(d.getHours())}${pad(d.getMinutes())}${pad(d.getSeconds())}`;
}

function csvCell(value) {
  let text = value === null || value === undefined ? "" : String(value);
  if (/^[=+\-@\t\r]/.test(text) || /^[\t\r ]+[=+\-@]/.test(text)) {
    text = "'" + text;
  }
  if (/[",\r\n]/.test(text)) {
    return `"${text.replace(/"/g, '""')}"`;
  }
  return text;
}

function downloadBlob(blob, filename) {
  const url = URL.createObjectURL(blob);
  const a = document.createElement("a");
  a.href = url;
  a.download = filename;
  a.style.display = "none";
  document.body.append(a);
  a.click();
  a.remove();
  setTimeout(() => URL.revokeObjectURL(url), 1000);
}

function exportCallsCsv() {
  if (!app.calls.length) return;
  const headers = ["ID", "时间", "客户端", "对话", "工具", "类型", "目标", "操作摘要", "工作目录", "耗时(ms)", "状态", "错误码"];
  const lines = [headers.map(csvCell).join(",")];
  app.calls.forEach((call) => {
    const row = [
      call.id,
      call.started_ms ? new Date(call.started_ms).toISOString() : "",
      call.client || "",
      call.session_id || call.session_key || "",
      call.name || "",
      call.kind || "",
      call.target || "",
      call.command_preview || "",
      call.cwd || "",
      call.duration_ms ?? "",
      call.status || "",
      call.rpc_error_code ?? "",
    ];
    lines.push(row.map(csvCell).join(","));
  });
  const blob = new Blob(["\uFEFF" + lines.join("\r\n")], { type: "text/csv;charset=utf-8" });
  downloadBlob(blob, `target-ops-calls-${exportTimestamp()}.csv`);
}

function exportCallsJson() {
  if (!app.calls.length) return;
  const payload = {
    exported_at: new Date().toISOString(),
    filters: {
      hours: app.hours,
      session: app.session?.key || null,
      client: app.client || null,
      target: app.target || null,
      tool: app.tool || null,
      status: app.status || null,
      search: app.search || null,
    },
    total_matched: app.data?.summary?.count ?? app.calls.length,
    exported_count: app.calls.length,
    calls: app.calls,
  };
  const blob = new Blob([JSON.stringify(payload, null, 2)], { type: "application/json;charset=utf-8" });
  downloadBlob(blob, `target-ops-calls-${exportTimestamp()}.json`);
}

async function refresh(more = false) {
  if (more && !app.loading && app.nextBefore === null) return;
  if (app.loading) {
    if (!more) {
      app.queuedReload = "reset";
    } else if (app.queuedReload !== "reset") {
      app.queuedReload = "more";
    }
    return;
  }
  app.loading = true;
  const seq = ++app.requestSeq;
  $("refresh").disabled = true;
  $("loadMore").disabled = true;
  $("errorBar").hidden = true;
  const params = new URLSearchParams({ hours: app.hours, limit: 60 });
  if (app.session) params.set("session", app.session.key);
  if (app.client) params.set("client", app.client);
  if (app.target) params.set("target", app.target);
  if (app.tool) params.set("tool", app.tool);
  if (app.status) params.set("status", app.status);
  if (app.search) params.set("search", app.search);
  if (more && app.nextBefore) params.set("before", app.nextBefore);
  try {
    const response = await fetch(`/dashboard/api?${params}`, { cache: "no-store", credentials: "same-origin" });
    if (!response.ok) throw new Error(`HTTP ${response.status}: ${response.status === 401 ? "认证未通过" : "无法读取活动数据"}`);
    const data = await response.json();
    if (seq !== app.requestSeq || app.queuedReload === "reset") return;
    app.data = data;
    if (app.session) {
      const matched = data.sessions.find((s) => s.key === app.session.key);
      if (matched) app.session = matched;
    }
    if (more) {
      app.calls.push(...data.calls);
      app.pagesLoaded++;
    } else {
      app.calls = data.calls;
      app.pagesLoaded = 1;
    }
    app.nextBefore = data.next_before;
    updateOptionCatalog(data);
    renderSummary(data); renderTrend(data); renderTopTools(data);
    renderSessions(data); renderCalls();
    if (app.pendingCallId !== null) {
      const targetCallId = app.pendingCallId;
      app.pendingCallId = null;
      openCallById(targetCallId);
    }
  } catch (err) {
    $("errorBar").textContent = `读取调用记录失败：${err.message}`;
    $("errorBar").hidden = false;
  } finally {
    const nextAction = app.queuedReload;
    app.queuedReload = null;
    app.loading = false;
    $("refresh").disabled = false;
    $("loadMore").disabled = false;
    if (nextAction === "reset") {
      refresh(false);
    } else if (nextAction === "more" && app.nextBefore !== null) {
      refresh(true);
    }
  }
}

function resetFilters() {
  app.session = null;
  app.client = ""; app.target = ""; app.tool = ""; app.status = ""; app.search = "";
  $("clientFilter").value = ""; $("targetFilter").value = "";
  $("toolFilter").value = ""; $("statusFilter").value = ""; $("search").value = "";
  syncErrorMetricState();
  syncUrl();
  refresh();
}

function isEditableTarget(el) {
  if (!el || !(el instanceof HTMLElement)) return false;
  const tag = el.tagName;
  return tag === "INPUT" || tag === "TEXTAREA" || tag === "SELECT" || el.isContentEditable;
}

function bind() {
  $("refresh").addEventListener("click", () => refresh());
  $("hours").addEventListener("change", (e) => {
    app.hours = Number(e.target.value);
    app.knownClients.clear();
    app.knownTargets.clear();
    app.knownTools.clear();
    syncUrl();
    refresh();
  });
  $("errorMetricCard").addEventListener("click", () => {
    app.status = app.status === "error" ? "" : "error";
    $("statusFilter").value = app.status;
    syncErrorMetricState();
    syncUrl();
    refresh();
  });
  $("clientFilter").addEventListener("change", (e) => { app.client = e.target.value; syncUrl(); refresh(); });
  $("targetFilter").addEventListener("change", (e) => { app.target = e.target.value; syncUrl(); refresh(); });
  $("toolFilter").addEventListener("change", (e) => { app.tool = e.target.value; syncUrl(); refresh(); });
  $("statusFilter").addEventListener("change", (e) => {
    app.status = e.target.value;
    syncErrorMetricState();
    syncUrl();
    refresh();
  });
  $("resetFilters").addEventListener("click", resetFilters);
  $("clearSession").addEventListener("click", () => filterSession(null));
  $("loadMore").addEventListener("click", () => refresh(true));
  $("exportCsv").addEventListener("click", exportCallsCsv);
  $("exportJson").addEventListener("click", exportCallsJson);
  $("prevCall").addEventListener("click", () => navigateCall(-1));
  $("nextCall").addEventListener("click", () => navigateCall(1));
  $("closeDrawer").addEventListener("click", () => closeDrawer());
  $("drawerOverlay").addEventListener("click", () => closeDrawer());
  document.addEventListener("keydown", (e) => {
    const drawerOpen = !$("drawerOverlay").hidden;
    if (e.key === "Escape" && drawerOpen) {
      e.preventDefault();
      closeDrawer();
      return;
    }
    if (e.metaKey || e.ctrlKey || e.altKey) return;
    if (drawerOpen) {
      if (isEditableTarget(e.target)) return;
      if (e.key === "ArrowUp" || e.key === "k") {
        e.preventDefault();
        navigateCall(-1);
      } else if (e.key === "ArrowDown" || e.key === "j") {
        e.preventDefault();
        navigateCall(1);
      }
      return;
    }
    if (e.key === "/" && !isEditableTarget(e.target)) {
      e.preventDefault();
      $("search").focus();
      $("search").select();
    }
  });
  let searchDebounce;
  $("search").addEventListener("input", (e) => {
    clearTimeout(searchDebounce);
    searchDebounce = setTimeout(() => {
      app.search = e.target.value.trim();
      syncUrl();
      refresh();
    }, 350);
  });
  document.querySelectorAll("[data-nav]").forEach((a) => {
    a.addEventListener("click", () => {
      document.querySelectorAll("[data-nav]").forEach((v) => v.classList.remove("active"));
      a.classList.add("active");
    });
  });
  setInterval(() => {
    if ($("autoRefresh").checked && !document.hidden && !app.loading && app.pagesLoaded === 1 && $("drawerOverlay").hidden)
      refresh();
  }, 15000);
}

readStateFromUrl();
bind();
refresh();
