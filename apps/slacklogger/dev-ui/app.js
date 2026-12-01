"use strict";

const API_PREFIX = "/api/v1";
const PAGE_LIMIT = 50;
const CHANNEL_LIMIT = 200;
const STALE_REQUEST = Symbol("stale request");
const INVALID_TIME = Symbol("invalid time");

const state = {
  profile: "a",
  tokens: { a: null, b: null },
  sessionEpoch: 0,
  viewEpoch: 0,
  workspaceEpoch: 0,
  threadEpoch: 0,
  controllers: new Set(),
  objectUrls: new Map(),
  me: null,
  workspaces: [],
  selectedWorkspaceId: null,
  channels: [],
  channelCursor: null,
  selectedChannelId: null,
  channelsLoading: false,
  messages: [],
  resultKind: "timeline",
  timelineCursor: null,
  searchCursor: null,
  searchRequest: null,
  resultsLoading: false,
  threadMessageId: null,
  threadParent: null,
  threadParentMissing: false,
  threadError: null,
  threadReplies: [],
  threadCursor: null,
  threadLoading: false,
  statusEpoch: 0,
  archiveStatus: null,
};

const mobileQuery = window.matchMedia("(max-width: 900px)");
const ui = { panel: null, returnFocus: null, threadTrigger: null };

class ApiFailure {
  constructor(status) {
    this.status = status;
  }
}

function element(id) {
  return document.getElementById(id);
}

function syncPanelAccessibility() {
  const mobile = mobileQuery.matches;
  for (const [name, id] of [["navigation", "navigationPane"], ["details", "detailPane"]]) {
    const panel = element(id);
    const open = mobile && ui.panel === name;
    panel.classList.toggle("is-open", open);
    panel.inert = mobile && !open;
    if (mobile && !open) {
      panel.setAttribute("aria-hidden", "true");
    } else {
      panel.removeAttribute("aria-hidden");
    }
    if (open) {
      panel.setAttribute("role", "dialog");
      panel.setAttribute("aria-modal", "true");
    } else {
      panel.removeAttribute("role");
      panel.removeAttribute("aria-modal");
    }
  }
  const modalOpen = mobile && ui.panel !== null;
  for (const node of document.querySelectorAll(".skip-link, .masthead, .readiness-band, .session-bar, .investigation-pane, .source-footer")) {
    node.inert = modalOpen;
  }
  document.body.classList.toggle("has-overlay", modalOpen);
  element("drawerScrim").hidden = !mobile || ui.panel !== "navigation";
  element("openNavigation").setAttribute("aria-expanded", String(mobile && ui.panel === "navigation"));
  element("openDetails").setAttribute("aria-expanded", String(mobile && ui.panel === "details"));
  element("closeThread").disabled = !mobile && !state.threadMessageId;
  element("closeThread").setAttribute("aria-label", mobile ? "スレッドと状態を閉じる" : "スレッドを閉じる");
}

function openMobilePanel(name) {
  if (!mobileQuery.matches) {
    return;
  }
  ui.returnFocus = document.activeElement;
  ui.panel = name;
  syncPanelAccessibility();
  element(name === "navigation" ? "closeNavigation" : "closeThread").focus();
}

function closeMobilePanel(returnFocus = true) {
  const previousPanel = ui.panel;
  const trigger = ui.returnFocus;
  ui.panel = null;
  ui.returnFocus = null;
  syncPanelAccessibility();
  if (previousPanel && returnFocus) {
    const fallback = element(previousPanel === "navigation" ? "openNavigation" : "openDetails");
    if (trigger instanceof HTMLElement && trigger.isConnected && trigger.getClientRects().length > 0 && !trigger.closest("[inert]")) {
      trigger.focus();
    } else if (mobileQuery.matches) {
      fallback.focus();
    } else {
      element("mainTitle").focus();
    }
  }
}

function closeThread() {
  const trigger = ui.threadTrigger;
  if (ui.panel === "details") {
    closeMobilePanel();
  }
  resetThreadView();
  if (!mobileQuery.matches) {
    if (trigger instanceof HTMLElement && trigger.isConnected) {
      trigger.focus();
    } else {
      element("mainTitle").focus();
    }
  }
}

function onLayoutChanged() {
  closeMobilePanel(false);
  const active = document.activeElement;
  if (active instanceof HTMLElement && (active.closest("[inert]") || active.getClientRects().length === 0)) {
    element("mainTitle").focus({ preventScroll: true });
  }
}

function onGlobalKeyDown(event) {
  if (event.isComposing) {
    return;
  }
  if ((event.metaKey || event.ctrlKey) && event.key.toLowerCase() === "k") {
    event.preventDefault();
    closeMobilePanel(false);
    element("searchQuery").focus();
    element("searchQuery").select();
    return;
  }
  if (event.key === "Escape") {
    if (ui.panel) {
      event.preventDefault();
      closeMobilePanel();
    } else if (state.threadMessageId) {
      event.preventDefault();
      closeThread();
    }
    return;
  }
  if (event.key !== "Tab" || !mobileQuery.matches || !ui.panel) {
    return;
  }
  const panel = element(ui.panel === "navigation" ? "navigationPane" : "detailPane");
  const focusable = [...panel.querySelectorAll("button:not(:disabled), a[href], input:not(:disabled), select:not(:disabled), summary, [tabindex]:not([tabindex='-1'])")]
    .filter((node) => node.getClientRects().length > 0 && !node.closest("[inert]"));
  const first = focusable[0];
  const last = focusable[focusable.length - 1];
  if (event.shiftKey && (document.activeElement === first || !panel.contains(document.activeElement))) {
    event.preventDefault();
    last?.focus();
  } else if (!event.shiftKey && (document.activeElement === last || !panel.contains(document.activeElement))) {
    event.preventDefault();
    first?.focus();
  }
}

function isCurrentSession(epoch) {
  return state.sessionEpoch === epoch;
}

function isCurrentView(sessionEpoch, viewEpoch) {
  return isCurrentSession(sessionEpoch) && state.viewEpoch === viewEpoch;
}

function isCurrentWorkspace(sessionEpoch, workspaceEpoch) {
  return isCurrentSession(sessionEpoch) && state.workspaceEpoch === workspaceEpoch;
}

function isCurrentThread(sessionEpoch, threadEpoch) {
  return isCurrentSession(sessionEpoch) && state.threadEpoch === threadEpoch;
}

function setStatus(node, text, kind) {
  node.textContent = text;
  if (kind) {
    node.dataset.state = kind;
  } else {
    delete node.dataset.state;
  }
}

function emptyMessage(container, text) {
  const message = document.createElement("p");
  message.className = "quiet-empty";
  message.textContent = text;
  container.replaceChildren(message);
  revokeDetachedObjectUrls();
}

function abortInflightRequests() {
  for (const controller of state.controllers) {
    controller.abort();
  }
  state.controllers.clear();
}

function revokeObjectUrls() {
  for (const url of [...state.objectUrls.keys()]) {
    revokeObjectUrl(url);
  }
}

function revokeDetachedObjectUrls() {
  for (const [url, resource] of state.objectUrls) {
    if (!resource.link.isConnected || !resource.button.isConnected) {
      revokeObjectUrl(url);
    }
  }
}

function revokeObjectUrl(url) {
  const resource = state.objectUrls.get(url);
  if (!resource) {
    return;
  }
  window.clearTimeout(resource.timer);
  URL.revokeObjectURL(url);
  resource.link.remove();
  if (resource.button.isConnected) {
    resource.button.disabled = false;
    resource.button.textContent = "再取得";
  }
  state.objectUrls.delete(url);
}

function resetThreadView() {
  if (ui.panel === "details") {
    closeMobilePanel(false);
  }
  ui.threadTrigger = null;
  state.threadEpoch += 1;
  state.threadMessageId = null;
  state.threadParent = null;
  state.threadParentMissing = false;
  state.threadError = null;
  state.threadReplies = [];
  state.threadCursor = null;
  state.threadLoading = false;
  element("threadCount").textContent = "—";
  element("threadContext").textContent = "保存済みの親投稿と返信を確認できます。";
  element("threadView").setAttribute("aria-busy", "false");
  element("moreReplies").hidden = true;
  emptyMessage(element("threadView"), "メッセージの「スレッドを見る」から開きます。");
  updateThreadSelection();
  revokeDetachedObjectUrls();
}

function resetSessionView() {
  const hadOverlay = ui.panel !== null;
  closeMobilePanel(false);
  state.sessionEpoch += 1;
  state.viewEpoch += 1;
  state.workspaceEpoch += 1;
  state.statusEpoch += 1;
  abortInflightRequests();
  revokeObjectUrls();

  state.me = null;
  state.workspaces = [];
  state.selectedWorkspaceId = null;
  state.channels = [];
  state.channelCursor = null;
  state.selectedChannelId = null;
  state.channelsLoading = false;
  state.messages = [];
  state.resultKind = "timeline";
  state.timelineCursor = null;
  state.searchCursor = null;
  state.searchRequest = null;
  state.resultsLoading = false;
  state.archiveStatus = null;
  resetThreadView();

  element("workspaceCount").textContent = "—";
  element("principalName").textContent = "未認証";
  element("channelCount").textContent = "—";
  element("statusChannels").textContent = "—";
  element("statusMessages").textContent = "—";
  element("statusJobs").textContent = "—";
  element("statusSearch").textContent = "—";
  element("moreChannels").hidden = true;
  element("moreResults").hidden = true;
  element("backToTimeline").hidden = true;
  element("refreshResults").disabled = true;
  element("refreshStatus").disabled = true;
  element("channelOnly").checked = false;
  element("channelOnly").disabled = true;
  element("searchQuery").value = "";
  element("fromTime").value = "";
  element("toTime").value = "";
  element("searchMode").value = "literal";
  element("resultOrder").textContent = "新しい順 · 表示は端末時刻";
  element("messageList").setAttribute("aria-busy", "false");
  element("channelList").setAttribute("aria-busy", "false");
  element("tokenFile").value = "";
  setStatus(element("resultsMeta"), "認証後、閲覧可能なチャンネルを選択します。");
  setStatus(element("channelStatus"), "");
  setStatus(element("statusMessage"), "未取得");
  element("mainTitle").textContent = "チャンネルを選択してください";
  emptyMessage(element("workspaceList"), "認証後に一覧を表示します。");
  emptyMessage(element("channelList"), "ワークスペースを選択してください。");
  emptyMessage(element("messageList"), "認証後、閲覧可能なチャンネルを選択します。");
  updateAuthStatus();
  updateTokenButton();
  if (hadOverlay) {
    element("tokenFile").focus();
  }
}

function updateAuthStatus(message, kind) {
  if (message) {
    setStatus(element("authStatus"), message, kind);
    return;
  }
  if (state.tokens[state.profile]) {
    setStatus(
      element("authStatus"),
      `利用者 ${state.profile.toUpperCase()} の token をこのタブのメモリに読み込みました。`,
      "ready",
    );
  } else {
    setStatus(
      element("authStatus"),
      "選択中の利用者の token ファイルを読み込んでください。値はこのタブのメモリだけに保持します。",
    );
  }
}

function expireCurrentProfile() {
  state.tokens[state.profile] = null;
  resetSessionView();
  updateAuthStatus("認証に失敗しました。選択中の利用者の token ファイルを読み込み直してください。", "error");
}

function updateTokenButton() {
  element("clearToken").disabled = !state.tokens.a && !state.tokens.b;
}

function apiUrl(path, parameters) {
  const url = new URL(path, window.location.origin);
  if (parameters) {
    for (const [key, value] of Object.entries(parameters)) {
      if (value !== null && value !== undefined) {
        url.searchParams.set(key, String(value));
      }
    }
  }
  return `${url.pathname}${url.search}`;
}

async function authorizedRequest(path, options, epoch, parseResponse) {
  const token = state.tokens[state.profile];
  if (!token) {
    throw new ApiFailure(401);
  }

  const controller = new AbortController();
  state.controllers.add(controller);
  const headers = new Headers({ Accept: options.accept || "application/json" });
  headers.set("Authorization", `Bearer ${token}`);
  if (options.body !== undefined) {
    headers.set("Content-Type", "application/json");
  }

  try {
    const response = await fetch(path, {
      method: options.method || "GET",
      headers,
      body: options.body === undefined ? undefined : JSON.stringify(options.body),
      credentials: "omit",
      cache: "no-store",
      mode: "same-origin",
      redirect: "error",
      referrerPolicy: "no-referrer",
      signal: controller.signal,
    });
    if (!isCurrentSession(epoch)) {
      throw STALE_REQUEST;
    }
    if (!response.ok) {
      throw new ApiFailure(response.status);
    }
    const value = await parseResponse(response);
    if (!isCurrentSession(epoch)) {
      throw STALE_REQUEST;
    }
    return value;
  } catch (error) {
    if (!isCurrentSession(epoch) || error === STALE_REQUEST || error?.name === "AbortError") {
      throw STALE_REQUEST;
    }
    if (error instanceof ApiFailure) {
      throw error;
    }
    throw new ApiFailure(0);
  } finally {
    state.controllers.delete(controller);
  }
}

function requestJson(path, epoch, options = {}) {
  return authorizedRequest(path, options, epoch, (response) => response.json());
}

function requestBytes(path, epoch) {
  return authorizedRequest(
    path,
    { accept: "application/octet-stream" },
    epoch,
    async (response) => new Blob([await response.arrayBuffer()], { type: "application/octet-stream" }),
  );
}

function failureText(failure, context) {
  switch (failure.status) {
    case 400:
      return "入力またはページ指定を確認してください。";
    case 401:
      return "認証に失敗しました。選択中の利用者の token ファイルを確認してください。";
    case 403:
      return "この操作は許可されていません。";
    case 404:
      return "対象は存在しないか、現在の利用者には表示できません。";
    case 409:
      if (context === "channels") {
        return "チャンネル一覧のページ情報が古くなりました。ワークスペースを選び直してください。";
      }
      if (context === "thread") {
        return "返信のページ情報が古くなりました。中央の「スレッドを見る」から読み直してください。";
      }
      return "ページ情報が古くなりました。先頭から読み直してください。";
    case 503:
      return context === "semantic"
        ? "意味検索は現在利用できません。文字列検索を試してください。"
        : "アーカイブは現在利用できません。時間をおいて再試行してください。";
    default:
      return failure.status === 0
        ? "loopback APIへ接続できません。サーバーの状態を確認してください。"
        : "要求を完了できませんでした。時間をおいて再試行してください。";
  }
}

function showFailure(node, failure, context) {
  if (failure === STALE_REQUEST) {
    return;
  }
  const safeFailure = failure instanceof ApiFailure ? failure : new ApiFailure(0);
  if (safeFailure.status === 401) {
    expireCurrentProfile();
    return;
  }
  setStatus(node, failureText(safeFailure, context), "error");
}

function validToken(value) {
  return typeof value === "string"
    && value.length > 0
    && value.length <= 4096
    && !/[^\x21-\x7e]/.test(value);
}

async function loadTokenFile(file) {
  const profile = state.profile;
  state.tokens[profile] = null;
  resetSessionView();
  const epoch = state.sessionEpoch;
  if (file.size > 4096) {
    updateAuthStatus("token ファイルを読み込めません。4 KB 以下の ASCII token ファイルを選択してください。", "error");
    updateTokenButton();
    return;
  }
  updateAuthStatus(`利用者 ${profile.toUpperCase()} の token ファイルを読み込んでいます。`);

  try {
    const token = await file.text();
    if (!isCurrentSession(epoch) || state.profile !== profile) {
      return;
    }
    if (!validToken(token)) {
      updateAuthStatus("token ファイルを読み込めません。空白・改行のない ASCII token を確認してください。", "error");
      updateTokenButton();
      return;
    }
    state.tokens[profile] = token;
    updateTokenButton();
    updateAuthStatus(`利用者 ${profile.toUpperCase()} の token をメモリ内に読み込み、認証を確認しています。`, "ready");
    await loadProfile(epoch);
  } catch {
    if (isCurrentSession(epoch) && state.profile === profile) {
      updateAuthStatus("token ファイルを読み込めませんでした。別のファイルを選択してください。", "error");
      updateTokenButton();
    }
  }
}

async function loadProfile(epoch) {
  if (!state.tokens[state.profile]) {
    return;
  }
  updateAuthStatus(`利用者 ${state.profile.toUpperCase()} の API 認証を確認しています。`);
  try {
    const me = await requestJson(`${API_PREFIX}/me`, epoch);
    if (!isCurrentSession(epoch)) {
      return;
    }
    state.me = me;
    element("principalName").textContent = typeof me.display_name === "string" && me.display_name ? me.display_name : "名称未設定";
    state.workspaces = Array.isArray(me.workspaces) ? me.workspaces : [];
    updateAuthStatus(`利用者 ${state.profile.toUpperCase()} として認証済みです。`, "ready");
    renderWorkspaceList();
    if (state.workspaces.length > 0) {
      selectWorkspace(state.workspaces[0].id);
    } else {
      emptyMessage(element("channelList"), "閲覧可能なワークスペースはありません。");
      emptyMessage(element("messageList"), "閲覧可能なワークスペースはありません。");
      setStatus(element("resultsMeta"), "閲覧可能なワークスペースはありません。");
    }
  } catch (failure) {
    if (isCurrentSession(epoch)) {
      showFailure(element("authStatus"), failure, "auth");
    }
  }
}

function renderWorkspaceList() {
  const list = element("workspaceList");
  const focusedId = list.contains(document.activeElement) ? document.activeElement.dataset.choiceId : null;
  element("workspaceCount").textContent = String(state.workspaces.length);
  if (state.workspaces.length === 0) {
    emptyMessage(list, state.me ? "閲覧可能なワークスペースはありません。" : "認証後に一覧を表示します。");
    return;
  }

  const buttons = state.workspaces.map((workspace) => {
    const button = document.createElement("button");
    button.type = "button";
    button.dataset.choiceId = workspace.id;
    button.className = "choice-button";
    button.setAttribute("aria-pressed", String(workspace.id === state.selectedWorkspaceId));
    button.textContent = typeof workspace.display_name === "string" && workspace.display_name
      ? workspace.display_name
      : "名称未設定";
    button.addEventListener("click", () => selectWorkspace(workspace.id));
    return button;
  });
  list.replaceChildren(...buttons);
  if (focusedId) {
    buttons.find((button) => button.dataset.choiceId === focusedId)?.focus({ preventScroll: true });
  }
}

function resetMainResults(message) {
  state.messages = [];
  state.resultKind = "timeline";
  state.timelineCursor = null;
  state.searchCursor = null;
  state.searchRequest = null;
  state.resultsLoading = false;
  element("moreResults").hidden = true;
  element("backToTimeline").hidden = true;
  element("resultOrder").textContent = "新しい順 · 表示は端末時刻";
  element("messageList").setAttribute("aria-busy", "false");
  element("refreshResults").disabled = !state.selectedChannelId;
  emptyMessage(element("messageList"), message);
  setStatus(element("resultsMeta"), message);
}

function selectWorkspace(workspaceId) {
  if (!state.workspaces.some((workspace) => workspace.id === workspaceId)) {
    return;
  }
  state.viewEpoch += 1;
  state.workspaceEpoch += 1;
  const epoch = state.sessionEpoch;
  const workspaceEpoch = state.workspaceEpoch;
  state.selectedWorkspaceId = workspaceId;
  state.channels = [];
  state.channelCursor = null;
  state.selectedChannelId = null;
  state.channelsLoading = false;
  state.archiveStatus = null;
  resetThreadView();
  resetMainResults("チャンネルを読み込んでいます。");
  element("channelCount").textContent = "0";
  element("channelOnly").checked = false;
  element("channelOnly").disabled = true;
  element("moreChannels").hidden = true;
  element("refreshStatus").disabled = false;
  element("statusChannels").textContent = "—";
  element("statusMessages").textContent = "—";
  element("statusJobs").textContent = "—";
  element("statusSearch").textContent = "—";
  setStatus(element("statusMessage"), "取得中…");
  setStatus(element("channelStatus"), "チャンネルを読み込んでいます。");
  element("mainTitle").textContent = "ワークスペースを読み込んでいます";
  renderWorkspaceList();
  renderChannelList();
  void loadChannels(false, epoch, workspaceEpoch);
  void loadArchiveStatus(workspaceId, epoch);
}

function renderChannelList() {
  const list = element("channelList");
  const focusedId = list.contains(document.activeElement) ? document.activeElement.dataset.choiceId : null;
  list.setAttribute("aria-busy", String(state.channelsLoading));
  element("channelCount").textContent = String(state.channels.length);
  if (state.channels.length === 0) {
    const message = state.channelsLoading
      ? "チャンネルを読み込んでいます。"
      : state.selectedWorkspaceId
        ? "閲覧可能なチャンネルはありません。"
        : "ワークスペースを選択してください。";
    emptyMessage(list, message);
  } else {
    const buttons = state.channels.map((channel) => {
      const button = document.createElement("button");
      button.type = "button";
      button.dataset.choiceId = channel.id;
      button.className = "choice-button";
      button.setAttribute("aria-pressed", String(channel.id === state.selectedChannelId));
      button.textContent = typeof channel.name === "string" && channel.name ? channel.name : "名称未設定";
      button.addEventListener("click", () => {
        selectChannel(channel.id);
        if (ui.panel === "navigation") {
          closeMobilePanel();
        }
      });
      return button;
    });
    list.replaceChildren(...buttons);
    if (focusedId) {
      buttons.find((button) => button.dataset.choiceId === focusedId)?.focus({ preventScroll: true });
    }
  }
  element("moreChannels").hidden = !state.channelCursor;
  element("moreChannels").disabled = state.channelsLoading;
}

async function loadChannels(nextPage, epoch = state.sessionEpoch, workspaceEpoch = state.workspaceEpoch) {
  const workspaceId = state.selectedWorkspaceId;
  if (!workspaceId || state.channelsLoading || !state.tokens[state.profile]) {
    return;
  }
  state.channelsLoading = true;
  renderChannelList();
  setStatus(element("channelStatus"), nextPage ? "追加チャンネルを読み込んでいます。" : "チャンネルを読み込んでいます。");
  const cursor = nextPage ? state.channelCursor : null;
  const url = apiUrl(`${API_PREFIX}/workspaces/${encodeURIComponent(workspaceId)}/channels`, {
    limit: CHANNEL_LIMIT,
    cursor,
  });

  try {
    const page = await requestJson(url, epoch);
    if (!isCurrentWorkspace(epoch, workspaceEpoch) || state.selectedWorkspaceId !== workspaceId) {
      return;
    }
    const items = Array.isArray(page.items) ? page.items : [];
    state.channels = nextPage ? state.channels.concat(items) : items;
    state.channelCursor = typeof page.next_cursor === "string" ? page.next_cursor : null;
    state.channelsLoading = false;
    setStatus(element("channelStatus"), "");
    renderChannelList();
    if (!state.selectedChannelId && state.channels.length > 0) {
      selectChannel(state.channels[0].id);
    }
  } catch (failure) {
    if (isCurrentWorkspace(epoch, workspaceEpoch) && state.selectedWorkspaceId === workspaceId) {
      if (failure instanceof ApiFailure && failure.status === 409) {
        state.channelCursor = null;
      }
      state.channelsLoading = false;
      renderChannelList();
      showFailure(element("channelStatus"), failure, "channels");
    }
  } finally {
    if (isCurrentWorkspace(epoch, workspaceEpoch) && state.channelsLoading) {
      state.channelsLoading = false;
      renderChannelList();
    }
  }
}

function selectChannel(channelId) {
  const channel = state.channels.find((item) => item.id === channelId);
  if (!channel) {
    return;
  }
  state.viewEpoch += 1;
  state.selectedChannelId = channelId;
  state.timelineCursor = null;
  state.searchCursor = null;
  state.searchRequest = null;
  state.resultKind = "timeline";
  state.messages = [];
  state.resultsLoading = false;
  resetThreadView();
  element("mainTitle").textContent = `#${channel.name}`;
  element("channelOnly").checked = true;
  element("channelOnly").disabled = false;
  element("refreshResults").disabled = false;
  element("moreResults").hidden = true;
  setStatus(element("resultsMeta"), "メッセージを読み込んでいます。");
  emptyMessage(element("messageList"), "メッセージを読み込んでいます。");
  renderChannelList();
  renderResultsControls();
  void loadTimeline(false, state.sessionEpoch, state.viewEpoch);
}

function renderResultsControls() {
  const hasNext = state.resultKind === "search" ? state.searchCursor : state.timelineCursor;
  element("moreResults").hidden = !hasNext;
  element("moreResults").disabled = state.resultsLoading;
  element("moreResults").textContent = state.resultKind === "search" ? "次の検索結果" : "次のページ";
  element("refreshResults").disabled = !state.selectedChannelId && !state.searchRequest;
  element("backToTimeline").hidden = state.resultKind !== "search" || !state.selectedChannelId;
  element("messageList").setAttribute("aria-busy", String(state.resultsLoading));
  element("resultOrder").textContent = state.resultKind === "search"
    ? "検索APIの返却順 · 表示は端末時刻"
    : "新しい順 · 表示は端末時刻";
}

async function loadTimeline(nextPage, epoch = state.sessionEpoch, viewEpoch = state.viewEpoch) {
  const workspaceId = state.selectedWorkspaceId;
  const channelId = state.selectedChannelId;
  if (!workspaceId || !channelId || state.resultsLoading || !state.tokens[state.profile]) {
    return;
  }
  state.resultKind = "timeline";
  state.resultsLoading = true;
  const cursor = nextPage ? state.timelineCursor : null;
  if (!nextPage) {
    state.messages = [];
    state.timelineCursor = null;
    emptyMessage(element("messageList"), "メッセージを読み込んでいます。");
  }
  setStatus(element("resultsMeta"), nextPage ? "過去のメッセージを読み込んでいます。" : "メッセージを読み込んでいます。");
  renderResultsControls();
  const url = apiUrl(
    `${API_PREFIX}/workspaces/${encodeURIComponent(workspaceId)}/channels/${encodeURIComponent(channelId)}/messages`,
    { limit: PAGE_LIMIT, cursor },
  );

  try {
    const page = await requestJson(url, epoch);
    if (!isCurrentView(epoch, viewEpoch)
      || state.selectedWorkspaceId !== workspaceId
      || state.selectedChannelId !== channelId) {
      return;
    }
    const items = Array.isArray(page.items) ? page.items : [];
    state.messages = nextPage ? state.messages.concat(items) : items;
    state.timelineCursor = typeof page.next_cursor === "string" ? page.next_cursor : null;
    renderMessageList();
    setStatus(
      element("resultsMeta"),
      state.messages.length === 0 ? "このチャンネルに表示できるメッセージはありません。" : `${formatCount(state.messages.length)} 件を表示中`,
    );
  } catch (failure) {
    if (isCurrentView(epoch, viewEpoch)) {
      if (failure instanceof ApiFailure && failure.status === 409) {
        state.timelineCursor = null;
      }
      showFailure(element("resultsMeta"), failure, "timeline");
      if (!nextPage && failure !== STALE_REQUEST && isCurrentView(epoch, viewEpoch)) {
        emptyMessage(element("messageList"), "チャンネルを選び直すか、先頭から再読込してください。");
      }
    }
  } finally {
    if (isCurrentView(epoch, viewEpoch)) {
      state.resultsLoading = false;
      renderResultsControls();
    }
  }
}

function formatCount(value) {
  if (typeof value !== "number" || !Number.isFinite(value)) {
    return "—";
  }
  return new Intl.NumberFormat("ja-JP", { maximumFractionDigits: 0 }).format(value);
}

function formatFileSize(value) {
  if (typeof value !== "number" || !Number.isFinite(value) || value < 0) {
    return "サイズ不明";
  }
  if (value < 1024) {
    return `${formatCount(value)} B`;
  }
  return `${(value / 1024).toFixed(1)} KB`;
}

function messageDate(message) {
  const timestamp = message.source?.ts;
  if (typeof timestamp !== "string" || !/^(0|[1-9]\d*)\.\d{6}$/.test(timestamp)) {
    return null;
  }
  const [seconds, fraction] = timestamp.split(".");
  const wholeSeconds = Number(seconds);
  if (!Number.isSafeInteger(wholeSeconds)) {
    return null;
  }
  // Only the display is rounded to milliseconds. The source string stays exact.
  const date = new Date(wholeSeconds * 1000 + Number(fraction.slice(0, 3)));
  return Number.isNaN(date.getTime()) ? null : date;
}

function channelLabel(message) {
  const channel = state.channels.find((item) => item.id === message.channel_id);
  return channel && typeof channel.name === "string"
    ? `#${channel.name}`
    : typeof message.source?.channel_id === "string"
      ? `チャンネル ID: ${message.source.channel_id}`
      : "チャンネル不明";
}

function makeMessageTime(message, includeDate) {
  const time = document.createElement("time");
  time.className = "message-time";
  const date = messageDate(message);
  if (!date) {
    time.textContent = "時刻不明";
    return time;
  }
  time.dateTime = date.toISOString();
  time.textContent = new Intl.DateTimeFormat("ja-JP", {
    ...(includeDate ? { year: "numeric", month: "2-digit", day: "2-digit" } : {}),
    hour: "2-digit",
    minute: "2-digit",
  }).format(date);
  const fullDate = new Intl.DateTimeFormat("ja-JP", { dateStyle: "long", timeStyle: "medium" }).format(date);
  time.title = `端末時刻: ${fullDate}`;
  time.setAttribute("aria-label", time.title);
  return time;
}

function makeProvenance(message) {
  const band = document.createElement("div");
  band.className = "provenance-band";
  const timestamp = document.createElement("span");
  timestamp.append(document.createTextNode("原文時刻 "));
  const timestampValue = document.createElement("code");
  timestampValue.textContent = typeof message.source?.ts === "string" ? message.source.ts : "不明";
  timestamp.append(timestampValue);
  const version = document.createElement("span");
  version.append(document.createTextNode("版 "));
  const versionValue = document.createElement("code");
  versionValue.textContent = typeof message.content_version === "string" ? message.content_version : "不明";
  version.append(versionValue);
  band.append(timestamp, version);
  for (const [label, value] of [["Slack team", message.source?.team_id], ["Slack channel", message.source?.channel_id]]) {
    if (typeof value === "string") {
      const source = document.createElement("span");
      source.append(document.createTextNode(`${label} `));
      const code = document.createElement("code");
      code.textContent = value;
      source.append(code);
      band.append(source);
    }
  }
  return band;
}

function sanitizedDownloadName(value) {
  const name = typeof value === "string" ? value : "attachment.bin";
  const safe = name
    .replace(/[\\/\u0000-\u001f\u007f]/g, "_")
    .replace(/[\u202a-\u202e\u2066-\u2069]/g, "")
    .trim()
    .slice(0, 180);
  return safe || "attachment.bin";
}

function makeAttachmentList(files, message) {
  const list = document.createElement("ul");
  list.className = "attachment-list";
  let readyCount = 0;
  for (const file of files) {
    const row = document.createElement("li");
    row.className = "attachment-row";
    const details = document.createElement("span");
    details.className = "attachment-name";
    details.textContent = typeof file.name === "string" && file.name ? file.name : "名称未設定";
    const metadata = document.createElement("span");
    metadata.className = "attachment-meta";
    metadata.textContent = `${formatFileSize(file.size)} · ${typeof file.mime_type === "string" ? file.mime_type : "種類不明"}`;
    details.append(metadata);

    if (file.state === "ready" && typeof file.id === "string") {
      readyCount += 1;
      const button = document.createElement("button");
      button.type = "button";
      button.className = "message-action";
      button.textContent = "検証して保存";
      button.setAttribute("aria-label", "添付ファイルを認証付きで取得して保存");
      button.addEventListener("click", () => void downloadAttachment(message, file, button));
      row.append(details, button);
    } else {
      const unavailable = document.createElement("span");
      unavailable.className = "attachment-meta";
      unavailable.textContent = "現在配信できません";
      row.append(details, unavailable);
    }
    list.append(row);
  }
  if (readyCount > 0) {
    const note = document.createElement("li");
    note.className = "attachment-note";
    note.textContent = "添付は認証付き fetch 後に保存します。画面内プレビューや外部画像取得は行いません。";
    list.append(note);
  }
  return list;
}

function makeUnresolvedAttachmentList(files) {
  const reasons = new Map([
    ["metadata_missing", "メタデータ不足"],
    ["tombstoned", "削除済み記録"],
    ["deleted", "削除済み"],
    ["access_limited", "アクセス制限"],
    ["hidden_by_limit", "表示上限制限"],
  ]);
  const list = document.createElement("ul");
  list.className = "attachment-list unresolved-attachment-list";
  for (const file of files) {
    // Unknown/malformed metadata never gains a download affordance or route.
    const metadata = file && typeof file === "object" ? file : {};
    const row = document.createElement("li");
    row.className = "attachment-row unresolved-attachment-row";
    const details = document.createElement("span");
    details.className = "attachment-name";
    details.textContent = typeof metadata.name === "string" && metadata.name.trim()
      ? metadata.name : "名称不明";
    const label = document.createElement("span");
    label.className = "attachment-meta";
    label.textContent = "添付情報未解決";
    details.append(label);
    const reason = document.createElement("span");
    reason.className = "attachment-meta unresolved-attachment-reason";
    reason.textContent = reasons.get(metadata.reason) || "理由不明";
    row.append(details, reason);
    list.append(row);
  }
  return list;
}

function makeMessageCard(message, options = {}) {
  const card = document.createElement("article");
  card.className = "message-card";
  if (typeof message.id === "string") {
    card.dataset.messageId = message.id;
  }
  card.classList.toggle("is-thread-selected", message.id === state.threadMessageId);
  const header = document.createElement("header");
  header.className = "message-heading";
  const author = document.createElement("p");
  author.className = "message-author";
  const displayName = typeof message.author?.display_name === "string" ? message.author.display_name : "";
  const userId = typeof message.author?.slack_user_id === "string" ? message.author.slack_user_id : "投稿者不明";
  const avatar = document.createElement("span");
  avatar.className = "message-avatar";
  avatar.setAttribute("aria-hidden", "true");
  avatar.textContent = Array.from((displayName || userId).trim()).slice(0, 2).join("") || "?";
  author.textContent = displayName || userId;
  if (displayName && userId && displayName !== userId) {
    const id = document.createElement("span");
    id.className = "message-user-id";
    id.textContent = userId;
    author.append(id);
  }
  header.append(author, makeMessageTime(message, options.showChannel === true || options.allowThread === false));
  if (options.showChannel) {
    const context = document.createElement("span");
    context.className = "message-channel";
    context.textContent = channelLabel(message);
    header.append(context);
  }
  card.append(avatar, header);

  const body = document.createElement("p");
  body.className = "message-text";
  body.textContent = typeof message.body?.text === "string" ? message.body.text : "";
  const record = document.createElement("details");
  record.className = "message-record";
  const summary = document.createElement("summary");
  summary.textContent = "記録情報";
  record.append(summary, makeProvenance(message));
  card.append(body, record);

  const actions = document.createElement("div");
  actions.className = "message-actions";
  if (options.allowThread !== false) {
    const threadButton = document.createElement("button");
    threadButton.type = "button";
    threadButton.className = "message-action";
    const replyCount = Number(message.thread?.stored_reply_count);
    const knownReplyCount = Number.isFinite(replyCount) && replyCount >= 0 ? Math.trunc(replyCount) : null;
    threadButton.textContent = knownReplyCount === null
      ? "スレッドを見る"
      : `スレッドを見る（${formatCount(knownReplyCount)} 件）`;
    threadButton.addEventListener("click", () => void openThread(message, threadButton));
    actions.append(threadButton);
  }
  card.append(actions);

  const files = Array.isArray(message.files) ? message.files : [];
  if (files.length > 0) {
    card.append(makeAttachmentList(files, message));
  }
  const unresolvedFiles = Array.isArray(message.unresolved_files) ? message.unresolved_files : [];
  if (unresolvedFiles.length > 0) {
    card.append(makeUnresolvedAttachmentList(unresolvedFiles));
  }
  return card;
}

function renderMessageList() {
  const list = element("messageList");
  if (state.messages.length === 0) {
    emptyMessage(list, "表示できるメッセージはありません。");
    return;
  }
  const rows = [];
  let previousDay = null;
  for (const message of state.messages) {
    if (state.resultKind === "timeline") {
      const date = messageDate(message);
      const day = date
        ? new Intl.DateTimeFormat("ja-JP", { year: "numeric", month: "long", day: "numeric", weekday: "short" }).format(date)
        : "時刻不明";
      if (day !== previousDay) {
        const divider = document.createElement("p");
        divider.className = "day-divider";
        divider.textContent = day;
        rows.push(divider);
        previousDay = day;
      }
    }
    rows.push(makeMessageCard(message, { showChannel: state.resultKind === "search" }));
  }
  list.replaceChildren(...rows);
  revokeDetachedObjectUrls();
}

function updateThreadSelection() {
  for (const card of element("messageList").querySelectorAll(".message-card")) {
    card.classList.toggle("is-thread-selected", card.dataset.messageId === state.threadMessageId);
  }
  element("closeThread").disabled = !mobileQuery.matches && !state.threadMessageId;
}

function toUtcIso(value) {
  if (!value) {
    return null;
  }
  const date = new Date(value);
  return Number.isNaN(date.getTime()) ? INVALID_TIME : date.toISOString();
}

function makeSearchRequest() {
  const query = element("searchQuery").value;
  if (!query.trim()) {
    return { error: "検索語を入力してください。" };
  }
  const from = toUtcIso(element("fromTime").value);
  const to = toUtcIso(element("toTime").value);
  if (from === INVALID_TIME || to === INVALID_TIME) {
    return { error: "期間の入力を確認してください。" };
  }
  if (from && to && Date.parse(from) > Date.parse(to)) {
    return { error: "開始時刻は終了時刻より前にしてください。" };
  }
  const channelIds = element("channelOnly").checked && state.selectedChannelId
    ? [state.selectedChannelId]
    : [];
  return {
    query,
    mode: element("searchMode").value === "semantic" ? "semantic" : "literal",
    channel_ids: channelIds,
    sender_ids: [],
    from,
    to,
    limit: 20,
    cursor: null,
  };
}

async function submitSearch(event) {
  event?.preventDefault();
  if (!state.selectedWorkspaceId || !state.tokens[state.profile]) {
    setStatus(element("resultsMeta"), "先に token を読み込み、ワークスペースを選択してください。", "error");
    return;
  }
  const request = makeSearchRequest();
  if (request.error) {
    setStatus(element("resultsMeta"), request.error, "error");
    return;
  }

  state.viewEpoch += 1;
  const epoch = state.sessionEpoch;
  const viewEpoch = state.viewEpoch;
  state.resultKind = "search";
  state.searchRequest = { ...request, channel_ids: [...request.channel_ids], cursor: null };
  state.searchCursor = null;
  state.timelineCursor = null;
  state.messages = [];
  state.resultsLoading = true;
  element("mainTitle").textContent = "検索結果";
  emptyMessage(element("messageList"), "検索しています。");
  setStatus(element("resultsMeta"), "検索しています。");
  renderResultsControls();
  await runSearchPage(false, epoch, viewEpoch);
}

async function runSearchPage(nextPage, epoch = state.sessionEpoch, viewEpoch = state.viewEpoch) {
  const workspaceId = state.selectedWorkspaceId;
  if (!workspaceId || !state.searchRequest || !isCurrentView(epoch, viewEpoch)) {
    state.resultsLoading = false;
    return;
  }
  state.resultsLoading = true;
  const request = {
    ...state.searchRequest,
    channel_ids: [...state.searchRequest.channel_ids],
    cursor: nextPage ? state.searchCursor : null,
  };
  setStatus(element("resultsMeta"), nextPage ? "次の検索結果を読み込んでいます。" : "検索しています。");
  renderResultsControls();

  try {
    const response = await requestJson(
      `${API_PREFIX}/workspaces/${encodeURIComponent(workspaceId)}/search`,
      epoch,
      { method: "POST", body: request },
    );
    if (!isCurrentView(epoch, viewEpoch) || state.selectedWorkspaceId !== workspaceId) {
      return;
    }
    const hits = Array.isArray(response.items) ? response.items : [];
    const messages = hits.map((hit) => hit?.message).filter((message) => message && typeof message === "object");
    state.messages = nextPage ? state.messages.concat(messages) : messages;
    state.searchCursor = typeof response.next_cursor === "string" ? response.next_cursor : null;
    renderMessageList();
    const modeLabel = request.mode === "semantic" ? "意味検索" : "文字列検索";
    const partial = response.partial === true ? "・一部の結果" : "";
    setStatus(
      element("resultsMeta"),
      `${modeLabel} · ${formatCount(state.messages.length)} 件${partial}`,
    );
  } catch (failure) {
    if (isCurrentView(epoch, viewEpoch)) {
      if (failure instanceof ApiFailure && failure.status === 409) {
        state.searchCursor = null;
      }
      showFailure(element("resultsMeta"), failure, request.mode);
      if (!nextPage && failure !== STALE_REQUEST && isCurrentView(epoch, viewEpoch)) {
        emptyMessage(element("messageList"), "検索条件を変更して、もう一度検索してください。");
      }
    }
  } finally {
    if (isCurrentView(epoch, viewEpoch)) {
      state.resultsLoading = false;
      renderResultsControls();
    }
  }
}

async function loadMoreResults() {
  if (state.resultsLoading) {
    return;
  }
  const epoch = state.sessionEpoch;
  const viewEpoch = state.viewEpoch;
  if (state.resultKind === "search") {
    await runSearchPage(true, epoch, viewEpoch);
  } else {
    await loadTimeline(true, epoch, viewEpoch);
  }
}

async function refreshResults() {
  if (state.searchRequest) {
    const request = { ...state.searchRequest, channel_ids: [...state.searchRequest.channel_ids], cursor: null };
    state.viewEpoch += 1;
    state.resultKind = "search";
    state.searchRequest = request;
    state.searchCursor = null;
    state.messages = [];
    state.resultsLoading = true;
    emptyMessage(element("messageList"), "検索しています。");
    const viewEpoch = state.viewEpoch;
    renderResultsControls();
    await runSearchPage(false, state.sessionEpoch, viewEpoch);
    return;
  }
  if (state.selectedChannelId) {
    state.viewEpoch += 1;
    state.timelineCursor = null;
    state.messages = [];
    state.resultsLoading = false;
    emptyMessage(element("messageList"), "メッセージを読み込んでいます。");
    const viewEpoch = state.viewEpoch;
    renderResultsControls();
    await loadTimeline(false, state.sessionEpoch, viewEpoch);
  }
}

function renderThreadView() {
  const view = element("threadView");
  view.setAttribute("aria-busy", String(state.threadLoading));
  if (state.threadError) {
    const error = document.createElement("p");
    error.className = "quiet-empty";
    error.dataset.state = "error";
    error.textContent = state.threadError;
    view.replaceChildren(error);
    revokeDetachedObjectUrls();
    element("threadCount").textContent = String(state.threadReplies.length);
    element("moreReplies").hidden = !state.threadCursor;
    element("moreReplies").disabled = state.threadLoading;
    return;
  }
  const cards = [];
  if (state.threadParentMissing) {
    const missing = document.createElement("p");
    missing.className = "parent-missing-note";
    missing.textContent = "親投稿は保存されていません。認可済みの返信を表示しています。";
    cards.push(missing);
  } else if (state.threadParent) {
    const parentLabel = document.createElement("p");
    parentLabel.className = "eyebrow";
    parentLabel.textContent = "親投稿";
    cards.push(parentLabel, makeMessageCard(state.threadParent, { allowThread: false }));
  }

  if (state.threadReplies.length > 0) {
    const replyLabel = document.createElement("p");
    replyLabel.className = "eyebrow";
    replyLabel.textContent = `返信 · ${formatCount(state.threadReplies.length)} 件を表示`;
    cards.push(replyLabel, ...state.threadReplies.map((reply) => makeMessageCard(reply, { allowThread: false })));
  } else if (state.threadParent && !state.threadLoading) {
    const noReplies = document.createElement("p");
    noReplies.className = "quiet-empty";
    noReplies.textContent = "保存された返信はありません。";
    cards.push(noReplies);
  }

  if (cards.length === 0) {
    emptyMessage(view, state.threadLoading ? "スレッドを読み込んでいます。" : "スレッドを表示できません。");
  } else {
    view.replaceChildren(...cards);
    revokeDetachedObjectUrls();
  }
  element("threadCount").textContent = String(state.threadReplies.length);
  element("moreReplies").hidden = !state.threadCursor;
  element("moreReplies").disabled = state.threadLoading;
}

async function openThread(message, trigger) {
  const workspaceId = message.workspace_id;
  if (!workspaceId || workspaceId !== state.selectedWorkspaceId || !state.tokens[state.profile]) {
    return;
  }
  state.threadEpoch += 1;
  state.threadMessageId = message.id;
  state.threadParent = null;
  state.threadParentMissing = false;
  state.threadError = null;
  state.threadReplies = [];
  state.threadCursor = null;
  state.threadLoading = false;
  ui.threadTrigger = trigger instanceof HTMLElement ? trigger : null;
  element("threadContext").textContent = `${channelLabel(message)} · 保存済みの親投稿と返信`;
  element("threadCount").textContent = "…";
  element("moreReplies").hidden = true;
  emptyMessage(element("threadView"), "スレッドを読み込んでいます。");
  updateThreadSelection();
  openMobilePanel("details");
  await loadThreadPage(false, state.sessionEpoch, state.threadEpoch);
}

async function loadThreadPage(nextPage, epoch = state.sessionEpoch, threadEpoch = state.threadEpoch) {
  const workspaceId = state.selectedWorkspaceId;
  const messageId = state.threadMessageId;
  if (!workspaceId || !messageId || state.threadLoading || !state.tokens[state.profile]) {
    return;
  }
  state.threadLoading = true;
  state.threadError = null;
  const cursor = nextPage ? state.threadCursor : null;
  renderThreadView();
  const url = apiUrl(
    `${API_PREFIX}/workspaces/${encodeURIComponent(workspaceId)}/messages/${encodeURIComponent(messageId)}/thread`,
    { limit: PAGE_LIMIT, cursor },
  );
  try {
    const result = await requestJson(url, epoch);
    if (!isCurrentThread(epoch, threadEpoch) || state.threadMessageId !== messageId) {
      return;
    }
    state.threadParent = result.parent || null;
    state.threadParentMissing = result.parent_missing === true;
    const replies = Array.isArray(result.replies?.items) ? result.replies.items : [];
    state.threadReplies = nextPage ? state.threadReplies.concat(replies) : replies;
    state.threadCursor = typeof result.replies?.next_cursor === "string" ? result.replies.next_cursor : null;
  } catch (failure) {
    if (isCurrentThread(epoch, threadEpoch)) {
      if (failure instanceof ApiFailure && failure.status === 409) {
        state.threadCursor = null;
      }
      showFailure(element("threadView"), failure, "thread");
      if (failure !== STALE_REQUEST && isCurrentThread(epoch, threadEpoch)) {
        state.threadError = element("threadView").textContent;
      }
    }
  } finally {
    if (isCurrentThread(epoch, threadEpoch)) {
      state.threadLoading = false;
      renderThreadView();
    }
  }
}

async function loadArchiveStatus(workspaceId, epoch = state.sessionEpoch) {
  if (!workspaceId || !state.tokens[state.profile]) {
    return;
  }
  setStatus(element("statusMessage"), "取得中…");
  const workspaceEpoch = state.workspaceEpoch;
  const statusEpoch = ++state.statusEpoch;
  const isCurrentStatus = () => isCurrentWorkspace(epoch, workspaceEpoch)
    && state.selectedWorkspaceId === workspaceId
    && state.statusEpoch === statusEpoch;
  try {
    const result = await requestJson(
      `${API_PREFIX}/workspaces/${encodeURIComponent(workspaceId)}/status`,
      epoch,
    );
    if (!isCurrentStatus()) {
      return;
    }
    state.archiveStatus = result;
    renderArchiveStatus(result);
  } catch (failure) {
    if (isCurrentStatus()) {
      state.archiveStatus = null;
      for (const id of ["statusChannels", "statusMessages", "statusJobs", "statusSearch"]) {
        element(id).textContent = "—";
      }
      showFailure(element("statusMessage"), failure, "status");
    }
  }
}

function renderArchiveStatus(status) {
  element("statusChannels").textContent = formatCount(status.channel_count);
  element("statusMessages").textContent = formatCount(status.message_count);
  element("statusJobs").textContent = formatCount(status.pending_jobs);
  const search = element("statusSearch");
  search.textContent = status.semantic_ready === true ? "文字列・意味" : "文字列のみ";
  search.classList.toggle("state-warning", status.semantic_ready !== true);
  setStatus(
    element("statusMessage"),
    status.semantic_ready === true ? "API接続済み · 意味検索を利用できます" : "API接続済み · 意味検索は未準備です",
    "ready",
  );
}

async function downloadAttachment(message, file, button) {
  const workspaceId = message.workspace_id;
  if (!workspaceId || workspaceId !== state.selectedWorkspaceId || !state.tokens[state.profile]) {
    return;
  }
  const epoch = state.sessionEpoch;
  const isCurrentAttachment = () => isCurrentSession(epoch)
    && state.selectedWorkspaceId === workspaceId
    && button.isConnected;
  button.disabled = true;
  const originalLabel = button.textContent;
  button.textContent = "取得中…";
  let downloadReady = false;
  const url = `${API_PREFIX}/workspaces/${encodeURIComponent(workspaceId)}/files/${encodeURIComponent(file.id)}/content`;
  try {
    const blob = await requestBytes(url, epoch);
    if (!isCurrentAttachment()) {
      return;
    }
    const objectUrl = URL.createObjectURL(blob);
    const link = document.createElement("a");
    link.href = objectUrl;
    link.download = sanitizedDownloadName(file.name);
    link.rel = "noopener";
    link.className = "message-action";
    link.textContent = "保存する";
    link.setAttribute("aria-label", "取得済み添付ファイルを保存");
    const resource = { timer: 0, link, button };
    resource.timer = window.setTimeout(() => revokeObjectUrl(objectUrl), 60_000);
    state.objectUrls.set(objectUrl, resource);
    button.disabled = true;
    button.textContent = "取得済み";
    button.after(link);
    downloadReady = true;
  } catch (failure) {
    if (isCurrentAttachment()) {
      if (failure instanceof ApiFailure && failure.status === 401) {
        expireCurrentProfile();
        return;
      }
      const message = failure === STALE_REQUEST ? "" : failureText(failure instanceof ApiFailure ? failure : new ApiFailure(0), "file");
      button.textContent = message || originalLabel;
      button.setAttribute("aria-label", message || originalLabel);
    }
  } finally {
    if (isCurrentAttachment()) {
      if (!downloadReady) {
        button.disabled = false;
      }
      if (!downloadReady && button.textContent === "取得中…") {
        button.textContent = originalLabel;
      }
    }
  }
}

function clearAllTokens() {
  state.tokens.a = null;
  state.tokens.b = null;
  resetSessionView();
  updateAuthStatus();
}

function onProfileChanged(event) {
  const nextProfile = event.currentTarget.value === "b" ? "b" : "a";
  if (nextProfile === state.profile) {
    return;
  }
  state.profile = nextProfile;
  resetSessionView();
  if (state.tokens[nextProfile]) {
    void loadProfile(state.sessionEpoch);
  }
}

function onTokenSelected(event) {
  const input = event.currentTarget;
  const file = input.files?.[0];
  input.value = "";
  if (file) {
    void loadTokenFile(file);
  }
}

function clearMemoryOnPageHide() {
  state.tokens.a = null;
  state.tokens.b = null;
  resetSessionView();
}

element("profileSelect").addEventListener("change", onProfileChanged);
element("tokenFile").addEventListener("change", onTokenSelected);
element("clearToken").addEventListener("click", clearAllTokens);
element("moreChannels").addEventListener("click", () => void loadChannels(true));
element("moreResults").addEventListener("click", () => void loadMoreResults());
element("moreReplies").addEventListener("click", () => void loadThreadPage(true));
element("refreshResults").addEventListener("click", () => void refreshResults());
element("refreshStatus").addEventListener("click", () => {
  if (state.selectedWorkspaceId) {
    void loadArchiveStatus(state.selectedWorkspaceId);
  }
});
element("searchForm").addEventListener("submit", (event) => void submitSearch(event));
element("backToTimeline").addEventListener("click", () => {
  if (state.selectedChannelId) {
    selectChannel(state.selectedChannelId);
    element("mainTitle").focus();
  }
});
element("openNavigation").addEventListener("click", () => openMobilePanel("navigation"));
element("closeNavigation").addEventListener("click", () => closeMobilePanel());
element("drawerScrim").addEventListener("click", () => closeMobilePanel());
element("openDetails").addEventListener("click", () => openMobilePanel("details"));
element("closeThread").addEventListener("click", closeThread);
document.addEventListener("keydown", onGlobalKeyDown);
mobileQuery.addEventListener("change", onLayoutChanged);
window.addEventListener("pagehide", clearMemoryOnPageHide);

syncPanelAccessibility();
updateAuthStatus();
updateTokenButton();
