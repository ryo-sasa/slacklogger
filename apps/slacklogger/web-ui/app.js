"use strict";

// Standalone public viewer. Authentication is exclusively the server's HttpOnly
// cookie; API and login-control destinations are fixed same-origin paths.
const API_PREFIX = "/api/v1";
const PAGE_LIMIT = 50;
const LIVE_REFRESH_MS = 60_000;
const LIVE_MAX_PAGES = 4;
// Older-history window: messages created before the server boundary (now - 90 days).
const OLDER_WINDOW_PARAM = "older_than_90d";
const BOUNDARY_PATTERN = /^\d{4}-\d{2}-\d{2}T\d{2}:\d{2}:\d{2}\.\d{6}Z$/;
const STALE_REQUEST = Symbol("stale request");
const element = id => document.getElementById(id);
const mobileQuery = window.matchMedia("(max-width: 900px)");
// Touch devices get the history guard too, so an edge swipe cannot leave the archive.
const touchQuery = window.matchMedia("(pointer: coarse)");
const guardActive = () => mobileQuery.matches || touchQuery.matches;
const state = {
  sessionEpoch: 0, viewEpoch: 0, workspaceEpoch: 0, threadEpoch: 0, statusEpoch: 0,
  controllers: new Set(), me: null, workspaces: [], selectedWorkspaceId: null,
  channels: [], channelCursor: null, selectedChannelId: null, channelsLoading: false,
  messages: [], resultKind: "timeline", timelineCursor: null, searchCursor: null,
  searchRequest: null, resultsLoading: false, threadMessageId: null,
  threadParent: null, threadParentMissing: false, threadReplies: [], threadCursor: null,
  threadLoading: false, threadExpanded: false, archiveStatus: null, liveGap: false,
  userNames: new Map(), userNamesVersion: 0, customEmoji: null,
  // Recent-window state is per selected channel and kept only in memory.
  recentCutoff: null, recentOpen: false, recentDone: false, recentCursor: null,
};
const auth = { checking: false, suspended: false, loginReady: false, logoutPending: false, logoutUncertain: false,
  confirmationRequired: location.hash === "#account", identity: null, switching: false, switchComplete: false };
const ui = { panel: null, returnFocus: null, threadTrigger: null, showStatus: false, contentTab: "messages", viewport: null, threadViewport: null,
  mentions: { open: false, user: null, range: "week", epoch: 0, scroll: 0 } };
const panelWidths = { sidebar: 260, thread: 385 };
let liveTimer = null, liveGeneration = 0, liveInFlight = null, unseenMessages = 0;
// The open attachment preview. The PDF address outlives the dialog so that its tab can load it.
const preview = { token: 0, controller: null, pdfUrl: null };
// Set during pagehide so that no history.back() runs while the page is unloading.
let leavingPage = false;
let cardEvidence = new WeakMap();

class ApiFailure extends Error {
  constructor(status) { super("Request failed"); this.status = status; }
}
const currentSession = epoch => epoch === state.sessionEpoch;
const currentView = (epoch, view) => currentSession(epoch) && view === state.viewEpoch;
const currentWorkspace = (epoch, workspace) => currentSession(epoch) && workspace === state.workspaceEpoch;
const currentThread = (epoch, thread) => currentSession(epoch) && thread === state.threadEpoch;
const accountReady = () => Boolean(state.me) && !auth.suspended && !auth.checking && !auth.logoutPending && !auth.logoutUncertain && !auth.switching;
const hasSession = () => accountReady() && !auth.confirmationRequired;
const onlineVisible = () => document.visibilityState === "visible" && navigator.onLine !== false;
const formatCount = value => typeof value === "number" && Number.isFinite(value) ? new Intl.NumberFormat("ja-JP", { maximumFractionDigits: 0 }).format(value) : "—";
function node(tag, className, text) {
  const result = document.createElement(tag);
  if (className) result.className = className;
  if (text !== undefined) result.textContent = text;
  return result;
}
function setStatus(id, text, kind) {
  const target = typeof id === "string" ? element(id) : id;
  target.textContent = text;
  if (kind) target.dataset.state = kind; else delete target.dataset.state;
}
function emptyMessage(id, text) { element(id).replaceChildren(node("p", "quiet-empty", text)); }
function apiUrl(path, params = {}) {
  const query = new URLSearchParams();
  for (const [key, value] of Object.entries(params)) if (value !== null && value !== undefined) query.set(key, String(value));
  return path + (query.size ? `?${query}` : "");
}
function abortInflightRequests() {
  for (const controller of state.controllers) controller.abort();
  state.controllers.clear();
}
function stopLiveRefresh() {
  window.clearTimeout(liveTimer); liveTimer = null; liveGeneration += 1;
}
function concealArchive() {
  const hadPrivateFocus = element("archiveView").contains(document.activeElement) || element("accountConfirmation").contains(document.activeElement);
  element("archiveView").hidden = true; element("archiveView").inert = true;
  element("welcomeView").hidden = false;
  if (element("sessionDialog").open) element("sessionDialog").close();
  closePreview();
  if (hadPrivateFocus) element("welcomeHeading").focus({ preventScroll: true });
}
function showWelcome(message, kind, retry = false) {
  concealArchive();
  element("accountConfirmation").hidden = true;
  element("loginForm").hidden = false;
  element("switchGuide").hidden = !auth.switchComplete;
  setStatus("welcomeStatus", message, kind);
  element("retrySession").hidden = !retry;
  element("retryLogout").hidden = !auth.logoutUncertain;
  element("loginButton").disabled = !auth.loginReady || auth.checking || auth.logoutPending || auth.logoutUncertain;
}
function resetThreadView() {
  state.threadEpoch += 1; state.threadMessageId = null; state.threadParent = null;
  state.threadParentMissing = false; state.threadReplies = []; state.threadCursor = null;
  state.threadLoading = false; state.threadExpanded = false;
  ui.threadTrigger = null; ui.showStatus = false;
  element("threadCount").textContent = "—";
  element("threadContext").textContent = "保存済みの親メッセージと返信";
  element("threadView").setAttribute("aria-busy", "false");
  element("refreshThread").hidden = true; element("moreReplies").hidden = true;
  emptyMessage("threadView", "メッセージの「スレッドを見る」を押してください。");
  if (ui.panel === "details") closeMobilePanel(false);
  updateThreadSelection();
}
function resetSessionView() {
  // Advance before aborting: both fetch completion and body parsing are fenced.
  state.sessionEpoch += 1; state.viewEpoch += 1; state.workspaceEpoch += 1; state.statusEpoch += 1;
  stopLiveRefresh(); abortInflightRequests(); liveInFlight = null;
  auth.checking = false; auth.suspended = false; auth.loginReady = false;
  concealArchive(); closeMobilePanel(false); releasePreviewPdf();
  state.me = null; state.workspaces = []; state.selectedWorkspaceId = null; element("railMentions").hidden = true;
  state.channels = []; state.channelCursor = null; state.selectedChannelId = null; state.channelsLoading = false;
  state.messages = []; state.resultKind = "timeline"; state.timelineCursor = null;
  state.searchCursor = null; state.searchRequest = null; state.resultsLoading = false;
  state.archiveStatus = null; state.liveGap = false; unseenMessages = 0; clearUserNames(); state.customEmoji = null; resetRecentWindow();
  cardEvidence = new WeakMap(); ui.contentTab = "messages"; ui.viewport = null; ui.threadViewport = null;
  closeMentions(); setMentionRange("week");
  element("mentionFrom").value = ""; element("mentionTo").value = "";
  resetThreadView(); updateViewTabs();
  for (const id of ["workspaceCount", "channelCount", "statusChannels", "statusMessages", "statusJobs", "statusSearch"]) element(id).textContent = "—";
  element("principalName").textContent = "未ログイン"; element("sessionToggle").textContent = "本人";
  for (const id of ["sessionToggle", "connectionBadge"]) element(id).setAttribute("aria-label", "ログイン状態を開く");
  clearAccountConfirmation(); clearAccountAvatar("sessionAvatar");
  element("principalWorkspace").textContent = "";
  element("workspaceName").textContent = "ワークスペース"; renderWorkspaceIcon(null, "S");
  element("globalSearchLabel").textContent = "ワークスペース内を検索";
  element("mainTitle").textContent = "チャンネルを選択してください";
  element("connectionName").textContent = "ログイン状態";
  element("connectionWorkspace").textContent = ""; element("connectionWorkspace").hidden = true;
  element("workspacePicker").open = false; element("searchFilters").open = false;
  for (const id of ["searchForm", "moreChannels", "retryChannels", "moreResults", "backToTimeline", "jumpLatest", "recentControls"]) element(id).hidden = true;
  for (const id of ["refreshResults", "refreshStatus", "clearToken", "switchAccountSession", "channelOnly", "loginButton"]) element(id).disabled = true;
  element("channelOnly").checked = false;
  for (const id of ["searchQuery", "fromTime", "toTime"]) element(id).value = "";
  element("searchMode").value = "literal";
  for (const id of ["messageList", "channelList"]) element(id).setAttribute("aria-busy", "false");
  setStatus("authStatus", ""); setStatus("channelStatus", ""); setStatus("liveUpdateStatus", "");
  setStatus("statusMessage", "未取得"); setStatus("resultsMeta", "表示するチャンネルを選んでください。");
  element("resultOrder").hidden = true; element("resultOrder").textContent = "";
  emptyMessage("workspaceList", "ログイン後に一覧を表示します。");
  emptyMessage("channelList", "ワークスペースを選択してください。");
  emptyMessage("messageList", "表示するチャンネルを選んでください。");
}
function expireSession(discover = true) {
  resetSessionView();
  showWelcome("Slackアカウントでログインしてください。", undefined, true);
  if (discover && !auth.logoutPending && !auth.logoutUncertain) void discoverLogin(state.sessionEpoch);
}
async function request(path, epoch, options = {}) {
  if (!currentSession(epoch)) throw STALE_REQUEST;
  // No response-supplied URL is ever accepted as a request destination.
  if (!/^\/api\/v1\/(?:me|workspaces\/[^?#]+)(?:\?[^#]*)?$/.test(path)
      && !["/auth/slack/config", "/auth/slack/logout"].includes(path)) throw new ApiFailure(0);
  const controller = new AbortController(); state.controllers.add(controller);
  const deadline = window.setTimeout(() => controller.abort(), 15_000);
  const headers = { Accept: "application/json" };
  if (options.body !== undefined) headers["Content-Type"] = "application/json";
  try {
    const response = await fetch(path, {
      method: options.method || "GET", headers,
      body: options.body === undefined ? undefined : JSON.stringify(options.body),
      credentials: "same-origin", mode: "same-origin", cache: "no-store",
      redirect: "error", referrerPolicy: "no-referrer", signal: controller.signal,
    });
    if (!currentSession(epoch)) throw STALE_REQUEST;
    if (response.status === 401) {
      // This is deliberately independent of view/workspace epochs. Even an old
      // channel request's 401 must clear all private state for this session.
      expireSession(path !== "/auth/slack/config");
      throw STALE_REQUEST;
    }
    if (!response.ok || (options.expectedStatus && response.status !== options.expectedStatus)) throw new ApiFailure(response.status);
    const value = options.empty ? null : await response.json();
    if (!currentSession(epoch)) throw STALE_REQUEST;
    if (controller.signal.aborted) throw new ApiFailure(0);
    return value;
  } catch (failure) {
    if (!currentSession(epoch) || failure === STALE_REQUEST) throw STALE_REQUEST;
    throw failure instanceof ApiFailure ? failure : new ApiFailure(0);
  } finally { window.clearTimeout(deadline); state.controllers.delete(controller); }
}
function failureText(failure) {
  if (failure.status === 503) return "現在利用できません。時間をおいて再試行してください。";
  if (failure.status === 403 || failure.status === 404) return "対象が存在しないか、閲覧権限がありません。";
  if (failure.status === 409) return "表示情報が古くなりました。再読込してください。";
  if (failure.status === 400) return "入力またはページ指定を確認してください。";
  return "読み込めませんでした。接続を確認して再試行してください。";
}
function showFailure(id, failure) { if (failure !== STALE_REQUEST) setStatus(id, failureText(failure), "error"); }
async function discoverLogin(epoch) {
  try {
    const config = await request("/auth/slack/config", epoch);
    if (!currentSession(epoch)) return;
    const valid = config?.start === "/auth/slack/start" && config?.finish === "/auth/slack/finish"
      && config?.complete === "/auth/slack/complete" && config?.logout === "/auth/slack/logout"
      && config?.completion === "http_only_cookie";
    if (!valid) throw new ApiFailure(503);
    auth.loginReady = true;
    element("loginButton").disabled = auth.checking || auth.logoutPending || auth.logoutUncertain;
  } catch (failure) {
    if (currentSession(epoch) && failure !== STALE_REQUEST) {
      auth.loginReady = false;
      showWelcome("ログイン設定を取得できません。再試行してください。", "error", true);
    }
  }
}
function accountIdentity(me) {
  const account = me?.slack_account;
  return JSON.stringify([me.id, account.workspace_id, account.team_id, account.user_id]);
}
function validAccount(me) {
  const account = me?.slack_account;
  return me && typeof me.id === "string" && me.id.trim() && Array.isArray(me.workspaces)
    && account && typeof account.workspace_id === "string" && /^[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}$/.test(account.workspace_id)
    && ["team_id", "user_id", "display_name"].every(key => typeof account[key] === "string" && account[key].trim())
    && (account.workspace_name == null || typeof account.workspace_name === "string")
    && typeof account.avatar_available === "boolean";
}
function accountWorkspace(me) {
  const account = me.slack_account, teamId = account.team_id.trim();
  // Only this response's account or exactly matching workspace can supply the
  // label. A browsing selection or a previous account is never a fallback.
  const workspace = me.workspaces.find(item => item?.id === account.workspace_id);
  const name = [account.workspace_name, workspace?.display_name]
    .find(value => typeof value === "string" && value.trim() && value.trim() !== teamId);
  return name ? name.trim() : `Slack ID: ${teamId}`;
}
function clearAccountAvatar(id) {
  const target = element(id);
  for (const image of target.querySelectorAll("img")) image.removeAttribute("src");
  target.replaceChildren();
}
function renderAccountAvatar(id) {
  clearAccountAvatar(id);
  const account = state.me.slack_account, epoch = state.sessionEpoch, identity = auth.identity;
  const avatar = node("span", "account-avatar", Array.from(account.display_name.trim()).slice(0, 2).join(""));
  avatar.setAttribute("aria-hidden", "true"); element(id).append(avatar);
  if (!account.avatar_available || !accountReady()) return;
  const image = node("img", "account-avatar-image");
  image.alt = ""; image.width = 40; image.height = 40; image.decoding = "async"; image.referrerPolicy = "no-referrer";
  const current = () => currentSession(epoch) && accountReady() && auth.identity === identity
    && avatar.isConnected && image.parentElement === avatar && element(id).contains(avatar);
  image.addEventListener("load", () => { if (current()) image.classList.add("is-loaded"); else image.remove(); }, { once: true });
  image.addEventListener("error", () => image.remove(), { once: true });
  avatar.append(image); image.src = `${API_PREFIX}/me/avatar`;
}
function clearAccountConfirmation() {
  element("accountConfirmation").hidden = true;
  clearAccountAvatar("confirmationAvatar");
  for (const id of ["confirmationName", "confirmationWorkspace"]) element(id).textContent = "";
  for (const id of ["confirmAccount", "switchAccountConfirmation"]) element(id).disabled = true;
}
function showAccountConfirmation() {
  showWelcome("");
  const account = state.me.slack_account;
  element("confirmationName").textContent = account.display_name;
  element("confirmationWorkspace").textContent = accountWorkspace(state.me);
  element("loginForm").hidden = true; element("accountConfirmation").hidden = false;
  for (const id of ["confirmAccount", "switchAccountConfirmation"]) element(id).disabled = !accountReady();
  renderAccountAvatar("confirmationAvatar"); element("accountHeading").focus({ preventScroll: true });
}
function updatePerson() {
  const account = state.me.slack_account, name = account.display_name.trim(), workspace = accountWorkspace(state.me);
  element("principalName").textContent = name;
  element("principalWorkspace").textContent = workspace;
  element("sessionToggle").textContent = Array.from(name).slice(0, 1).join("") || "本人";
  for (const id of ["sessionToggle", "connectionBadge"]) element(id).setAttribute("aria-label", `ログイン状態を開く: ${name} / ワークスペース: ${workspace}`);
  element("clearToken").disabled = !hasSession(); element("switchAccountSession").disabled = !hasSession();
  element("connectionName").textContent = name;
  element("connectionWorkspace").textContent = `ワークスペース: ${workspace}`; element("connectionWorkspace").hidden = false;
  renderAccountAvatar("sessionAvatar");
  setStatus("authStatus", "Slackアカウントでログインしています。", "ready");
}
function openArchive() {
  if (!hasSession()) return;
  clearAccountConfirmation(); updatePerson(); renderWorkspaceList();
  element("welcomeView").hidden = true; element("archiveView").hidden = false; element("archiveView").inert = false;
  if (guardActive()) applyHistoryPlan(rootGuardPlan(history.state));
  if (state.selectedWorkspaceId) {
    restoreViewport(ui.viewport); restoreViewport(ui.threadViewport, element("threadView").closest(".thread-section"));
    renderChannelList(); renderResultsControls(); renderThreadControls();
    if (!state.channels.length) void loadChannels(false);
    if (!state.customEmoji) void loadCustomEmoji();
    // Search results remain manual, including across a visibility change.
    scheduleLiveRefresh(0);
  } else if (state.workspaces.length) selectWorkspace(state.workspaces[0].id);
  else {
    emptyMessage("channelList", "閲覧可能なワークスペースはありません。");
    emptyMessage("messageList", "閲覧可能なワークスペースはありません。");
    setStatus("resultsMeta", "閲覧可能なワークスペースはありません。");
  }
}
function confirmAccount() {
  if (!accountReady() || !auth.confirmationRequired) return;
  // This confirmation is a UI choice; the server still authorizes every read.
  // Keep the history entry's state: the root guard lives in it.
  if (location.hash === "#account") history.replaceState(history.state, "", location.pathname + location.search);
  auth.confirmationRequired = false; openArchive(); element("mainTitle").focus({ preventScroll: true });
}
async function checkSession(resume = false) {
  if (auth.checking || auth.logoutPending || auth.logoutUncertain) return;
  if (auth.switching) { showWelcome("SlackLoggerからログアウトしました。"); await discoverLogin(state.sessionEpoch); return; }
  if (!resume) resetSessionView();
  auth.checking = true;
  showWelcome("ログイン状態を確認しています。", undefined, false);
  const epoch = state.sessionEpoch;
  try {
    const me = await request(`${API_PREFIX}/me`, epoch);
    if (!currentSession(epoch)) return;
    if (!validAccount(me)) throw new ApiFailure(503);
    const identity = accountIdentity(me), changedIdentity = auth.identity !== null && auth.identity !== identity;
    const sameScope = resume && !changedIdentity && state.me
      && JSON.stringify(state.workspaces.map(w => w.id)) === JSON.stringify(me.workspaces.map(w => w?.id));
    if (!sameScope && state.me) resetSessionView();
    if (changedIdentity) auth.confirmationRequired = true;
    auth.identity = identity;
    state.me = me; state.workspaces = me.workspaces.filter(w => w && typeof w.id === "string");
    updateMentionAccess();
    auth.checking = false; auth.suspended = document.visibilityState !== "visible";
    if (auth.suspended) { showWelcome("画面に戻ったときにログイン状態を確認します。"); return; }
    if (auth.confirmationRequired) showAccountConfirmation(); else openArchive();
  } catch (failure) {
    if (!currentSession(epoch) || failure === STALE_REQUEST) return;
    resetSessionView(); showWelcome(failureText(failure), "error", true);
  }
}
async function logout(switchAccount = false) {
  if (auth.logoutPending) return;
  auth.switching ||= switchAccount; auth.switchComplete = false;
  resetSessionView(); auth.logoutPending = true; auth.logoutUncertain = false;
  showWelcome("ログアウトしています。");
  const epoch = state.sessionEpoch;
  try {
    await request("/auth/slack/logout", epoch, { method: "POST", empty: true, expectedStatus: 204 });
    if (!currentSession(epoch)) return;
    auth.logoutPending = false;
    auth.identity = null; auth.switchComplete = auth.switching;
    showWelcome(auth.switching ? "SlackLoggerからログアウトしました。" : "ログアウトしました。");
    await discoverLogin(epoch);
  } catch (failure) {
    // A 401 also wipes state centrally; it is not proof of server revocation.
    if (currentSession(epoch) || auth.logoutPending) {
      auth.logoutPending = false; auth.logoutUncertain = true;
      showWelcome("ログアウトの完了を確認できません。再試行してください。表示内容は消去しました。", "error");
    }
  }
}
function suspendSession() {
  if (!state.me || auth.logoutPending) return;
  ui.viewport = captureViewport(); ui.threadViewport = captureViewport(element("threadView").closest(".thread-section"));
  auth.suspended = true; auth.checking = false;
  state.sessionEpoch += 1; stopLiveRefresh(); abortInflightRequests(); liveInFlight = null;
  clearAccountAvatar("sessionAvatar"); clearAccountConfirmation();
  if (state.resultsLoading && state.resultKind === "search") setStatus("resultsMeta", "検索を中断しました。再読込してください。");
  if (state.channelsLoading) { setStatus("channelStatus", "チャンネルの読込を中断しました。"); element("retryChannels").hidden = false; }
  if (!state.archiveStatus) setStatus("statusMessage", "未取得です。更新ボタンで取得してください。");
  state.channelsLoading = false; state.resultsLoading = false; state.threadLoading = false;
  closeMobilePanel(false); showWelcome("ログイン状態の再確認まで、メッセージを非表示にします。");
}
function onVisibilityChanged() {
  if (document.visibilityState !== "visible") { stopLiveRefresh(); suspendSession(); return; }
  if (auth.suspended) void checkSession(true);
  else if (!state.me && !auth.logoutPending && !auth.logoutUncertain) void checkSession();
  else scheduleLiveRefresh(0);
}

// The letter stays until the icon has decoded, and for good when there is none.
// The browser tab shows the workspace's icon once the signed-in member could load
// it, and the app's own icon at any other time.
const APP_TAB_ICON = "/favicon.svg";
function showTabIcon(address = APP_TAB_ICON) {
  const link = element("tabIcon");
  if (link.getAttribute("href") === address) return;
  // The workspace image can be PNG, JPEG, GIF or WebP, so only the app icon names a type.
  if (address === APP_TAB_ICON) link.setAttribute("type", "image/svg+xml"); else link.removeAttribute("type");
  link.setAttribute("href", address);
}
function renderWorkspaceIcon(workspace, letter) {
  const rail = element("workspaceRail"), id = isCanonicalUuid(workspace?.id) ? workspace.id : "";
  // Keep a loaded icon, so that redrawing the list does not flash the letter.
  if (id && rail.dataset.iconWorkspace === id && rail.querySelector(".workspace-icon.is-loaded")) return;
  rail.textContent = letter; rail.classList.remove("has-icon"); rail.dataset.iconWorkspace = id;
  showTabIcon();
  if (!id || !hasSession()) return;
  const image = node("img", "workspace-icon");
  image.alt = ""; image.decoding = "async"; image.referrerPolicy = "no-referrer";
  image.addEventListener("load", () => { if (image.parentElement === rail) { image.classList.add("is-loaded"); rail.classList.add("has-icon"); showTabIcon(image.getAttribute("src")); } }, { once: true });
  image.addEventListener("error", () => image.remove(), { once: true });
  rail.append(image); image.src = `${API_PREFIX}/workspaces/${id}/icon`;
}
function renderWorkspaceList() {
  const selected = state.workspaces.find(w => w.id === state.selectedWorkspaceId);
  const name = selected?.display_name || "ワークスペース";
  element("workspaceName").textContent = name;
  element("globalSearchLabel").textContent = `${name}内を検索`;
  renderWorkspaceIcon(selected, Array.from(name).slice(0, 1).join("") || "S");
  element("workspaceCount").textContent = String(state.workspaces.length);
  element("workspaceList").replaceChildren(...state.workspaces.map(workspace => {
    const button = node("button", "choice-button", workspace.display_name || "名称未設定"); button.type = "button";
    button.dataset.choiceId = workspace.id; button.setAttribute("aria-pressed", String(workspace.id === state.selectedWorkspaceId));
    button.addEventListener("click", () => selectWorkspace(workspace.id)); return button;
  }));
}
function selectWorkspace(id) {
  if (!hasSession() || !state.workspaces.some(w => w.id === id)) return;
  state.workspaceEpoch += 1; state.viewEpoch += 1; state.statusEpoch += 1; stopLiveRefresh();
  closeMentions();
  state.selectedWorkspaceId = id; state.selectedChannelId = null;
  state.channels = []; state.channelCursor = null; state.channelsLoading = false;
  state.archiveStatus = null; state.searchRequest = null; state.messages = [];
  state.timelineCursor = null; state.searchCursor = null; state.resultsLoading = false;
  state.resultKind = "timeline"; state.liveGap = false; ui.contentTab = "messages"; clearUserNames(); state.customEmoji = null; resetRecentWindow();
  resetThreadView(); renderMessageList(); renderResultsControls();
  element("workspacePicker").open = false; element("channelOnly").checked = false; element("channelOnly").disabled = true;
  element("mainTitle").textContent = "チャンネルを選択してください";
  element("refreshStatus").disabled = false;
  for (const key of ["statusChannels", "statusMessages", "statusJobs", "statusSearch"]) element(key).textContent = "—";
  setStatus("resultsMeta", "チャンネルを読み込んでいます。"); setStatus("liveUpdateStatus", "");
  renderWorkspaceList(); renderChannelList(); void loadCustomEmoji(); void loadChannels(false); void loadArchiveStatus();
}
function renderChannelList() {
  const list = element("channelList");
  const focused = list.contains(document.activeElement) ? document.activeElement.dataset.choiceId : null;
  list.setAttribute("aria-busy", String(state.channelsLoading));
  element("channelCount").textContent = String(state.channels.length);
  if (!state.channels.length) emptyMessage("channelList", state.channelsLoading ? "チャンネルを読み込んでいます。" : "閲覧可能なチャンネルはありません。");
  else {
    const buttons = state.channels.map(channel => {
      const button = node("button", "choice-button", channel.name || "名称未設定"); button.type = "button";
      button.dataset.choiceId = channel.id; button.title = channel.name || "名称未設定";
      button.setAttribute("aria-pressed", String(state.resultKind === "timeline" && channel.id === state.selectedChannelId));
      button.addEventListener("click", () => { selectChannel(channel.id); closeMobilePanel(); }); return button;
    });
    list.replaceChildren(...buttons);
    if (focused) buttons.find(b => b.dataset.choiceId === focused)?.focus({ preventScroll: true });
  }
  element("moreChannels").hidden = !state.channelCursor; element("moreChannels").disabled = state.channelsLoading;
}
async function loadChannels(nextPage) {
  if (!hasSession() || !state.selectedWorkspaceId || state.channelsLoading) return;
  const epoch = state.sessionEpoch, workspace = state.workspaceEpoch, id = state.selectedWorkspaceId;
  state.channelsLoading = true; renderChannelList(); element("retryChannels").hidden = true;
  setStatus("channelStatus", "チャンネルを読み込んでいます。");
  try {
    const page = await request(apiUrl(`${API_PREFIX}/workspaces/${encodeURIComponent(id)}/channels`, { limit: 200, cursor: nextPage ? state.channelCursor : null }), epoch);
    if (!currentWorkspace(epoch, workspace)) return;
    state.channels = mergeMessages(nextPage ? state.channels : [], validItems(page.items));
    state.channelCursor = typeof page.next_cursor === "string" ? page.next_cursor : null;
    state.channelsLoading = false; setStatus("channelStatus", ""); renderChannelList();
    if (!state.selectedChannelId && state.channels.length) selectChannel(state.channels[0].id);
    else if (!state.channels.length) { emptyMessage("messageList", "閲覧可能なチャンネルはありません。"); setStatus("resultsMeta", "閲覧可能なチャンネルはありません。"); }
  } catch (failure) {
    if (currentWorkspace(epoch, workspace) && failure !== STALE_REQUEST) {
      state.channelsLoading = false; renderChannelList(); showFailure("channelStatus", failure); element("retryChannels").hidden = false;
    }
  }
}
function selectChannel(id) {
  const channel = state.channels.find(c => c.id === id);
  if (!channel || !hasSession()) return;
  leaveMentions();
  state.viewEpoch += 1; stopLiveRefresh(); unseenMessages = 0; state.liveGap = false;
  state.selectedChannelId = id; state.timelineCursor = null; state.searchCursor = null; state.searchRequest = null;
  resetRecentWindow();
  state.resultKind = "timeline"; state.messages = []; state.resultsLoading = false;
  resetThreadView(); element("mainTitle").textContent = `#${channel.name || "名称未設定"}`;
  element("channelOnly").checked = true; element("channelOnly").disabled = false;
  setStatus("liveUpdateStatus", "");
  renderChannelList(); void loadTimeline(false);
}
function validItems(items) { return Array.isArray(items) ? items.filter(item => item && typeof item === "object" && typeof item.id === "string") : []; }
function mergeMessages(previous, incoming) { return [...new Map([...previous, ...incoming].map(m => [m.id, m])).values()]; }
// Display names supplied by the server for the Slack user IDs in each response.
// Entries are only added for the selected workspace and are dropped on reset.
const USER_ID_PATTERN = /^[UW][A-Z0-9]{8,20}$/;
function clearUserNames() { state.userNames = new Map(); state.userNamesVersion += 1; }
function mergeUserNames(page) {
  const names = page?.user_names;
  if (!names || typeof names !== "object" || Array.isArray(names)) return;
  let changed = false;
  for (const [id, name] of Object.entries(names)) {
    if (!USER_ID_PATTERN.test(id) || typeof name !== "string" || !name.trim()) continue;
    if (state.userNames.get(id) !== name.trim()) { state.userNames.set(id, name.trim()); changed = true; }
  }
  if (changed) state.userNamesVersion += 1;
}
// Custom emoji of the selected workspace: names with a stored image, and names
// that stand for a standard emoji. Names without either stay as text.
const EMOJI_ID_PATTERN = /^[0-9a-f]{64}$/;
function customEmojiResolver(result, workspace) {
  const entries = value => new Map(value && typeof value === "object" && !Array.isArray(value) ? Object.entries(value) : []);
  const images = entries(result?.images), aliases = entries(result?.aliases);
  return name => {
    const base = name.replace(/::skin-tone-[2-6]$/, "");
    const id = images.get(base);
    if (typeof id === "string" && EMOJI_ID_PATTERN.test(id)) return { src: `${API_PREFIX}/workspaces/${workspace}/emoji/${id}` };
    const standard = aliases.get(base);
    const text = typeof standard === "string" ? window.SlackEmoji?.lookup(standard) : null;
    return text ? { text } : null;
  };
}
async function loadCustomEmoji() {
  if (!hasSession() || !isCanonicalUuid(state.selectedWorkspaceId)) return;
  const epoch = state.sessionEpoch, workspace = state.workspaceEpoch, id = state.selectedWorkspaceId;
  try {
    const result = await request(`${API_PREFIX}/workspaces/${id}/emoji`, epoch);
    if (!currentWorkspace(epoch, workspace)) return;
    state.customEmoji = customEmojiResolver(result, id);
    // Redraw what arrived before the names did.
    if (state.messages.length) renderMessageList(true);
    if (state.threadParent || state.threadReplies.length) renderThreadView(true);
  } catch { /* The names stay as text. */ }
}
function renderResultsControls() {
  const more = element("moreResults"), list = element("messageList"), timeline = state.resultKind === "timeline";
  if (timeline && more.nextElementSibling !== list) list.before(more);
  else if (!timeline && list.nextElementSibling !== more) list.after(more);
  more.hidden = !(timeline ? state.timelineCursor : state.searchCursor);
  more.disabled = state.resultsLoading; more.textContent = timeline ? "さらに過去のメッセージを読み込む" : "次の検索結果";
  more.classList.toggle("is-history-loader", timeline);
  element("refreshResults").disabled = state.resultsLoading || (!state.selectedChannelId && !state.searchRequest);
  element("backToTimeline").hidden = timeline || !state.selectedChannelId;
  list.setAttribute("aria-busy", String(state.resultsLoading));
  const sortNote = element("resultOrder"); sortNote.hidden = timeline; sortNote.textContent = timeline ? "" : "検索結果順 · 時刻は端末の設定で表示";
  renderRecentControls();
}
function resetRecentWindow() {
  state.recentCutoff = null; state.recentOpen = false; state.recentDone = false; state.recentCursor = null;
}
function timelineStatus(count) {
  if (!count) return state.recentOpen ? "このチャンネルに表示できるメッセージはありません。" : "3か月より前のメッセージはありません。最近3か月のメッセージは下のボタンで表示できます。";
  return state.recentOpen
    ? `${formatCount(count)} 件を表示中（古い順、新しいものは下）· 保存済みメッセージを60秒ごとに更新`
    : `${formatCount(count)} 件を表示中（3か月より前のメッセージ・古い順、新しいものは下）`;
}
function formatBoundary(cutoff) {
  const date = new Date(`${cutoff.slice(0, 19)}Z`);
  return Number.isNaN(date.getTime()) ? "日時不明" : new Intl.DateTimeFormat("ja-JP", { year: "numeric", month: "numeric", day: "numeric", hour: "2-digit", minute: "2-digit" }).format(date);
}
function renderRecentControls() {
  const box = element("recentControls"), button = element("recentResults");
  const visible = hasSession() && state.resultKind === "timeline" && Boolean(state.selectedChannelId) && Boolean(state.recentCutoff) && ui.contentTab === "messages";
  box.hidden = !visible;
  if (!visible) return;
  const label = formatBoundary(state.recentCutoff);
  element("recentBoundary").textContent = !state.recentOpen
    ? `3か月前の境目（${label}）より前のメッセージを表示しています。`
    : state.recentDone ? `3か月前の境目（${label}）以降のメッセージまで表示しています。` : `3か月前の境目（${label}）以降を表示中。続きがあります。`;
  button.hidden = state.recentOpen && state.recentDone;
  button.disabled = state.resultsLoading;
  button.textContent = state.recentOpen ? "さらに新しいメッセージを読み込む" : "最近3か月のメッセージを表示";
}
// Loads the recent window oldest-first, starting at the boundary returned by the
// older-history request. The boundary is the exact server value, so no message
// falls between the two windows.
async function loadRecent(continuing) {
  if (!hasSession() || !state.selectedChannelId || state.resultKind !== "timeline" || state.resultsLoading || !state.recentCutoff) return;
  if (continuing && state.recentDone) return;
  const epoch = state.sessionEpoch, view = state.viewEpoch;
  const workspace = state.selectedWorkspaceId, channel = state.selectedChannelId, from = state.recentCutoff;
  // A stale cursor (409) restarts from the boundary; mergeMessages drops the repeated items.
  const cursor = continuing ? state.recentCursor : null;
  const hadFocus = element("recentResults").contains(document.activeElement);
  state.resultsLoading = true; stopLiveRefresh();
  setStatus("resultsMeta", "最近3か月のメッセージを読み込んでいます。"); renderResultsControls();
  try {
    const page = await request(apiUrl(`${API_PREFIX}/workspaces/${encodeURIComponent(workspace)}/channels/${encodeURIComponent(channel)}/messages`, { limit: PAGE_LIMIT, from, cursor }), epoch);
    if (!currentView(epoch, view)) return;
    mergeUserNames(page);
    const items = validItems(page.items);
    state.messages = mergeMessages(state.messages, items);
    state.recentCursor = typeof page.next_cursor === "string" ? page.next_cursor : null;
    state.recentOpen = true; state.recentDone = !state.recentCursor;
    renderMessageList(); renderResultsControls();
    // Items arrive oldest-first, so the first item of this batch is the first new row.
    const list = element("messageList");
    const anchor = items.length ? [...list.querySelectorAll(".message-card")].find(card => card.dataset.messageId === items[0].id) : null;
    if (anchor) list.scrollTop += anchor.getBoundingClientRect().top - list.getBoundingClientRect().top;
    setStatus("resultsMeta", timelineStatus(state.messages.length));
  } catch (failure) {
    if (currentView(epoch, view) && failure !== STALE_REQUEST) {
      showFailure("resultsMeta", failure);
      if (failure.status === 409) state.recentCursor = null;
    }
  } finally {
    if (currentView(epoch, view)) {
      state.resultsLoading = false; renderResultsControls(); scheduleLiveRefresh();
      if (hadFocus) element(element("recentResults").hidden ? "messageList" : "recentResults").focus({ preventScroll: true });
    }
  }
}
async function loadTimeline(nextPage) {
  if (!hasSession() || !state.selectedChannelId || state.resultsLoading) return;
  stopLiveRefresh();
  const epoch = state.sessionEpoch, view = state.viewEpoch;
  const workspace = state.selectedWorkspaceId, channel = state.selectedChannelId;
  state.resultsLoading = true;
  if (!nextPage) { state.messages = []; state.timelineCursor = null; emptyMessage("messageList", "メッセージを読み込んでいます。"); }
  setStatus("resultsMeta", "メッセージを読み込んでいます。"); renderResultsControls();
  try {
    const page = await request(apiUrl(`${API_PREFIX}/workspaces/${encodeURIComponent(workspace)}/channels/${encodeURIComponent(channel)}/messages`, { limit: PAGE_LIMIT, cursor: nextPage ? state.timelineCursor : null, window: OLDER_WINDOW_PARAM }), epoch);
    if (!currentView(epoch, view)) return;
    mergeUserNames(page);
    const viewport = nextPage ? captureViewport() : null;
    state.messages = mergeMessages(nextPage ? state.messages : [], validItems(page.items));
    state.timelineCursor = typeof page.next_cursor === "string" ? page.next_cursor : null;
    // The first boundary is kept for the whole channel view; later pages keep the same window.
    if (!nextPage || !state.recentCutoff) state.recentCutoff = typeof page.cutoff === "string" && BOUNDARY_PATTERN.test(page.cutoff) ? page.cutoff : null;
    if (!nextPage || !state.timelineCursor) state.liveGap = false;
    renderMessageList(); renderResultsControls(); restoreViewport(viewport);
    setStatus("resultsMeta", timelineStatus(state.messages.length));
  } catch (failure) {
    if (currentView(epoch, view) && failure !== STALE_REQUEST) {
      showFailure("resultsMeta", failure);
      if (!nextPage) emptyMessage("messageList", "表示を再読込してください。");
      if (failure.status === 409) state.timelineCursor = null;
    }
  } finally {
    if (currentView(epoch, view)) { state.resultsLoading = false; renderResultsControls(); scheduleLiveRefresh(); }
  }
}

function scheduleLiveRefresh(delay = LIVE_REFRESH_MS) {
  window.clearTimeout(liveTimer); liveTimer = null;
  if (!hasSession() || !onlineVisible() || (!state.selectedChannelId && !state.threadMessageId)) return;
  // Message list updates start only after the recent window has been shown once.
  if (state.resultKind === "timeline" && !state.recentOpen && !state.threadMessageId) return;
  if (state.resultKind === "search" && !state.threadMessageId) return;
  // The message list is not updated while it is hidden behind the mention statistics.
  if (ui.mentions.open) return;
  liveTimer = window.setTimeout(() => { liveTimer = null; void refreshQuietly(); }, delay);
}
async function refreshQuietly() {
  if (!hasSession() || !onlineVisible()) return;
  if (liveInFlight || state.resultsLoading || state.threadLoading) { scheduleLiveRefresh(); return; }
  const run = { epoch: state.sessionEpoch, view: state.viewEpoch, generation: liveGeneration };
  liveInFlight = run;
  const current = () => currentView(run.epoch, run.view) && run.generation === liveGeneration && hasSession() && onlineVisible();
  try {
    let refreshed = false;
    if (!ui.mentions.open && state.resultKind === "timeline" && state.selectedChannelId && state.recentOpen && state.messages.length) {
      const known = new Set(state.messages.map(m => m.id)), incoming = [];
      let cursor = null, overlap = false;
      const path = `${API_PREFIX}/workspaces/${encodeURIComponent(state.selectedWorkspaceId)}/channels/${encodeURIComponent(state.selectedChannelId)}/messages`;
      for (let pageNumber = 0; pageNumber < LIVE_MAX_PAGES; pageNumber += 1) {
        const page = await request(apiUrl(path, { limit: PAGE_LIMIT, cursor }), run.epoch);
        if (!current()) return;
        mergeUserNames(page);
        const items = validItems(page.items); incoming.push(...items);
        overlap ||= items.some(m => known.has(m.id)); cursor = typeof page.next_cursor === "string" ? page.next_cursor : null;
        if (overlap || !cursor || !known.size) break;
      }
      const viewport = captureViewport(), followsLatest = atBottom(element("messageList")) && ui.contentTab === "messages";
      const added = new Set(incoming.filter(m => !known.has(m.id)).map(m => m.id)).size;
      state.messages = mergeMessages(cursor ? state.messages : [], incoming);
      // The newest-page scan never moves the older-history cursor, which belongs to the boundary query.
      if (!cursor) { state.liveGap = false; state.timelineCursor = null; }
      else if (!overlap) state.liveGap = true;
      if (!followsLatest) unseenMessages += added;
      renderMessageList(true); renderResultsControls(); restoreViewport(followsLatest ? null : viewport); updateJumpLatest();
      setStatus("resultsMeta", timelineStatus(state.messages.length));
      refreshed = true;
      // Sequential, bounded count reads avoid a late timeline response replacing
      // the newer stored-reply total supplied by the thread endpoint.
      const bounds = element("messageList").getBoundingClientRect(), incomingIds = new Set(incoming.map(m => m.id));
      const visibleIds = ui.contentTab === "messages" ? [...element("messageList").querySelectorAll(".message-card")]
        .filter(card => card.getBoundingClientRect().bottom > bounds.top && card.getBoundingClientRect().top < bounds.bottom)
        .map(card => card.dataset.messageId).filter(id => id !== state.threadMessageId && !incomingIds.has(id)).slice(0, 6) : [];
      for (const id of visibleIds) {
        const result = await request(apiUrl(`${API_PREFIX}/workspaces/${encodeURIComponent(state.selectedWorkspaceId)}/messages/${encodeURIComponent(id)}/thread`, { limit: 1 }), run.epoch);
        if (!current()) return; mergeUserNames(result); syncThreadParent(result.parent);
      }
    }
    if (state.threadMessageId && !ui.showStatus && (!mobileQuery.matches || ui.panel === "details")) {
      const success = await loadThreadPage(false, true, current);
      if (success === false) throw new ApiFailure(0);
      refreshed ||= success === true;
    }
    if (!current() || !refreshed) return;
    const stamp = new Intl.DateTimeFormat("ja-JP", { hour: "2-digit", minute: "2-digit" }).format(new Date());
    setStatus("liveUpdateStatus", state.liveGap ? "新着メッセージが多いため一部のみ更新しました。表示を再読込してください。" : `表示更新 ${stamp} · 60秒ごと${state.resultKind === "search" ? "（返信のみ）" : ""}`, state.liveGap ? "warning" : "ready");
  } catch (failure) {
    if (current() && failure !== STALE_REQUEST) setStatus("liveUpdateStatus", "表示更新に失敗しました。再試行します。手動でも再読込できます。", "error");
  } finally { if (liveInFlight === run) liveInFlight = null; scheduleLiveRefresh(); }
}

function messageDate(message) {
  const ts = message.source?.ts;
  if (typeof ts !== "string" || !/^(0|[1-9]\d*)\.\d{6}$/.test(ts)) return null;
  const [seconds, fraction] = ts.split(".");
  if (!Number.isSafeInteger(Number(seconds))) return null;
  const date = new Date(Number(seconds) * 1000 + Number(fraction.slice(0, 3)));
  return Number.isNaN(date.getTime()) ? null : date;
}
function chronologicalMessages(messages) {
  const compare = (a, b) => a < b ? -1 : a > b ? 1 : 0;
  const parts = m => /^(0|[1-9]\d*)\.(\d{6})$/.exec(typeof m.source?.ts === "string" ? m.source.ts : "");
  return [...messages].sort((left, right) => {
    const a = parts(left), b = parts(right);
    if (!a || !b) return a ? 1 : b ? -1 : 0;
    return a[1].length - b[1].length || compare(a[1], b[1]) || compare(a[2], b[2]) || compare(left.id, right.id);
  });
}
function atBottom(list) { return list.scrollHeight - list.scrollTop - list.clientHeight < 100; }
function captureViewport(list = element("messageList")) {
  const top = list.getBoundingClientRect().top;
  const card = [...list.querySelectorAll(".message-card")].find(item => item.getBoundingClientRect().bottom > top);
  return { top: list.scrollTop, height: list.scrollHeight, messageId: card?.dataset.messageId, offset: card ? card.getBoundingClientRect().top - top : 0 };
}
function restoreViewport(previous, list = element("messageList")) {
  if (!previous) { list.scrollTop = list.scrollHeight; return; }
  const card = [...list.querySelectorAll(".message-card")].find(item => item.dataset.messageId === previous.messageId);
  if (card) list.scrollTop += card.getBoundingClientRect().top - list.getBoundingClientRect().top - previous.offset;
  else list.scrollTop = previous.top + list.scrollHeight - previous.height;
}
function updateJumpLatest() {
  const bottom = atBottom(element("messageList")); if (bottom) unseenMessages = 0;
  element("jumpLatest").hidden = !hasSession() || ui.contentTab !== "messages" || state.resultKind !== "timeline" || !state.recentOpen || bottom;
  element("jumpLatest").textContent = unseenMessages ? `新着 ${formatCount(unseenMessages)} 件 · 最新のメッセージへ ↓` : "最新のメッセージへ ↓";
}
// Mention period dates: begin.  The chosen period of the mention statistics.
// Weeks start on Monday and every date is a Japanese one, whatever the device's
// time zone is.  Nothing here sets the window of the message list.
const JST_OFFSET = 9 * 3600000, DAY_LENGTH = 86400000;
function japaneseToday(now) { return Math.floor((now + JST_OFFSET) / DAY_LENGTH); }
// A day number counts Japanese calendar days from 1970-01-01.
function dayDate(day) { return new Date(day * DAY_LENGTH); }
function dayStart(day) { return day * DAY_LENGTH - JST_OFFSET; }
function dayNumber(year, month, date) { return Date.UTC(year, month, date) / DAY_LENGTH; }
// [first day, day after the last one], or null when a chosen date is unusable.
function mentionDays(range, from, to, now) {
  const today = japaneseToday(now), date = dayDate(today), monday = today - (date.getUTCDay() + 6) % 7;
  const month = offset => dayNumber(date.getUTCFullYear(), date.getUTCMonth() + offset, 1);
  if (range === "week") return [monday, monday + 7];
  if (range === "lastWeek") return [monday - 7, monday];
  if (range === "month") return [month(0), month(1)];
  if (range === "lastMonth") return [month(-1), month(0)];
  const chosen = value => { const m = /^(\d{4})-(\d{2})-(\d{2})$/.exec(value); return m ? dayNumber(Number(m[1]), Number(m[2]) - 1, Number(m[3])) : null; };
  const first = chosen(from), last = chosen(to);
  return first === null || last === null || last < first || last - first >= 1830 || dayDate(first).getUTCFullYear() < 2000 ? null : [first, last + 1];
}
// The first and last day, with the years only when one of them is not this year.
function periodLabel(first, last, now) {
  const thisYear = dayDate(japaneseToday(now)).getUTCFullYear(), dates = [first, last].map(dayDate);
  const withYear = dates.some(date => date.getUTCFullYear() !== thisYear);
  return dates.map(date => `${withYear ? `${date.getUTCFullYear()}/` : ""}${date.getUTCMonth() + 1}/${date.getUTCDate()}`).join("〜");
}
function mentionQuery([first, end]) {
  const instant = day => new Date(dayStart(day)).toISOString().replace(/Z$/, "000Z");
  return { from: instant(first), to: instant(end) };
}
// Mention period dates: end.
// Mention statistics.
function replyRate(counts) { return counts.received > 0 ? `${Math.round(counts.replied / counts.received * 100)}%` : ""; }
function replyTime(seconds) {
  if (!Number.isSafeInteger(seconds) || seconds < 0) return "";
  if (seconds < 60) return "1分未満";
  const minutes = Math.floor(seconds / 60), hours = Math.floor(minutes / 60), days = Math.floor(hours / 24);
  if (days) return hours % 24 ? `${days}日${hours % 24}時間` : `${days}日`;
  if (hours) return minutes % 60 ? `${hours}時間${minutes % 60}分` : `${hours}時間`;
  return `${minutes}分`;
}
function setMentionRange(range) {
  ui.mentions.range = range;
  for (const button of element("mentionRange").querySelectorAll("button")) {
    const selected = button.dataset.range === range;
    button.classList.toggle("selected", selected); button.setAttribute("aria-pressed", String(selected));
  }
  element("mentionCustom").hidden = range !== "custom";
}
// The large figures above a table.  An item without a value is left out.
function mentionFigures(items) {
  const list = node("dl", "mention-figures");
  for (const [label, value, unit] of items) {
    if (!value) continue;
    const item = node("div"), figure = node("dd", "", value);
    if (unit) figure.append(node("span", "mention-figure-unit", unit));
    item.append(node("dt", "", label), figure); list.append(item);
  }
  return list;
}
// A count and a bar as long as its share of the largest count in the table.
// The lengths are set through the CSSOM, which the static CSP allows.
function countBar(value, most) {
  const wrap = node("span", "mention-count"), track = node("span", "mention-count-track");
  track.setAttribute("aria-hidden", "true");
  if (value > 0) { const fill = node("span", "mention-count-fill"); fill.style.width = `${value / Math.max(most, 1) * 100}%`; track.append(fill); }
  wrap.append(node("span", "mention-count-number", formatCount(value)), track);
  return wrap;
}
const mostReceived = rows => Math.max(1, ...rows.map(row => row.received));
// Each heading is [text, tooltip, class of the column].
function mentionTable(label, headings, rows) {
  const wrap = node("div", "mention-table-wrap"), table = node("table", "mention-table"), head = node("thead"), body = node("tbody"), line = node("tr");
  // The roles stay when a narrow screen lays the rows out as blocks.
  table.setAttribute("role", "table"); table.setAttribute("aria-label", label);
  head.setAttribute("role", "rowgroup"); body.setAttribute("role", "rowgroup"); line.setAttribute("role", "row");
  for (const [text, title, className] of headings) {
    const cell = node("th", className || "", text); cell.scope = "col"; cell.setAttribute("role", "columnheader");
    if (title) cell.title = title;
    line.append(cell);
  }
  head.append(line);
  for (const { cells, mine } of rows) {
    const row = node("tr", mine ? "is-me" : ""); row.setAttribute("role", "row");
    cells.forEach((value, index) => {
      const cell = node("td", headings[index][2] || ""); cell.setAttribute("role", "cell"); cell.dataset.label = headings[index][0];
      if (typeof value === "string") cell.textContent = value; else cell.append(value);
      row.append(cell);
    });
    body.append(row);
  }
  table.append(head, body); wrap.append(table); return wrap;
}
const mentionName = name => typeof name === "string" && name.trim() ? name : "名前未取得";
function renderMentionOverview(data) {
  const body = element("mentionBody");
  body.replaceChildren(mentionFigures([["メンション", formatCount(data.totals.received), "件"]]));
  if (!data.people.length) { body.append(node("p", "quiet-empty", "この期間のメンションはありません。")); return; }
  const most = mostReceived(data.people);
  const rows = data.people.map(person => {
    const mine = person.user_id === data.me, open = node("button", "text-button mention-person", mentionName(person.name));
    open.type = "button"; open.dataset.userId = person.user_id;
    open.addEventListener("click", () => { ui.mentions.user = person.user_id; void loadMentions(); });
    const name = node("span"); name.append(open); if (mine) name.append(node("span", "mention-own", "自分"));
    return { mine, cells: [name, countBar(person.received, most), replyRate(person), replyTime(person.reply_seconds_median),
      Number.isSafeInteger(person.broadcast) ? formatCount(person.broadcast) : ""] };
  });
  body.append(mentionTable("人ごとのメンション", [["名前", "", "mention-name-cell"], ["受けた数", "", "mention-count-cell"], ["返信をした割合"], ["返信までの時間", "返信をしたメンションの中央値"],
    ["@channel などでメンションされた数", "今参加しているチャンネルの @channel、@here、@everyone の数", "mention-wide-heading"]], rows));
}
// The lines of the count axis are 1, 2 or 5 times a power of ten apart, with at most four above zero.
function chartStep(most) {
  for (let power = 1; ; power *= 10) for (const unit of [1, 2, 5]) if (most <= unit * power * 4) return unit * power;
}
// A column for each week.  Up to 13 weeks carry their date and count; more weeks
// carry the month at its first week.  Pointing at a column or tapping it shows its week and count.
function weekChart(weeks) {
  const most = mostReceived(weeks), step = chartStep(most), top = Math.ceil(most / step) * step, dense = weeks.length > 13;
  const section = node("div", "mention-trend"), heading = node("div", "mention-heading-row"), readout = node("p", "mention-chart-readout");
  const chart = node("div", dense ? "mention-chart is-dense" : "mention-chart"), plot = node("div", "mention-chart-plot");
  const columns = node("div", "mention-chart-columns"), axis = node("div", "mention-chart-axis");
  chart.setAttribute("aria-hidden", "true");
  for (let value = 0; value <= top; value += step) {
    const line = node("span", "mention-chart-line"); line.style.bottom = `${value / top * 100}%`;
    line.append(node("span", "mention-chart-tick", formatCount(value))); plot.append(line);
  }
  for (const week of weeks) {
    const date = /^(\d{4})-(\d{2})-(\d{2})$/.exec(week.week_start), month = date ? Number(date[2]) : null;
    const column = node("div", "mention-chart-column"), bar = node("span", "mention-chart-bar");
    bar.style.height = `${week.received / top * 100}%`;
    column.dataset.readout = `${date ? `${date[1]}/${month}/${Number(date[3])} の週` : ""}　${formatCount(week.received)} 件`;
    if (week.received > 0) column.append(node("span", "mention-chart-value", formatCount(week.received)));
    column.append(bar); columns.append(column);
    axis.append(node("span", "", !date ? "" : !dense ? `${month}/${Number(date[3])}` : Number(date[3]) <= 7 ? `${month}月` : ""));
  }
  // A narrow screen shows every other label of more than six, counted from the newest week.
  const labels = [...axis.children].filter(label => label.textContent).reverse();
  if (labels.length > 6) labels.forEach((label, index) => label.classList.toggle("is-alternate", index % 2 === 1));
  const show = event => {
    const column = event.target.closest(".mention-chart-column"); if (!column) return;
    for (const other of columns.children) other.classList.toggle("is-active", other === column);
    readout.textContent = column.dataset.readout;
  };
  columns.addEventListener("pointerover", show); columns.addEventListener("click", show);
  const table = mentionTable("週ごとの推移", [["週"], ["受けた数"]], weeks.map(week => ({ cells: [`${week.week_start.replaceAll("-", "/")} の週`, formatCount(week.received)] })));
  table.classList.add("visually-hidden");
  plot.append(columns); chart.append(plot, axis);
  heading.append(node("h2", "mention-heading", "週ごとの推移"), readout); section.append(heading, chart, table);
  return section;
}
function renderMentionDetail(data) {
  const body = element("mentionBody"), summary = data.summary;
  element("mentionTitle").textContent = `${mentionName(data.name)} へのメンション`;
  body.replaceChildren(mentionFigures([["受けた数", formatCount(summary.received), "件"], ["返信をした割合", replyRate(summary)], ["返信までの時間", replyTime(summary.reply_seconds_median)]]));
  if (data.weeks.length) body.append(weekChart(data.weeks));
  body.append(node("h2", "mention-heading", "チャンネルごと"));
  const most = mostReceived(data.channels);
  if (data.channels.length) body.append(mentionTable("チャンネルごと", [["チャンネル", "", "mention-name-cell"], ["受けた数", "", "mention-count-cell"], ["返信をした割合"]],
    data.channels.map(c => ({ cells: [`#${c.name || "名称未設定"}`, countBar(c.received, most), replyRate(c)] }))));
  else body.append(node("p", "quiet-empty", "この期間のメンションはありません。"));
}
async function loadMentions() {
  const view = ui.mentions;
  if (!hasSession() || !view.open || !state.selectedWorkspaceId) return;
  const epoch = ++view.epoch, session = state.sessionEpoch, user = view.user;
  stopLiveRefresh(); resetThreadView();
  element("mentionBack").hidden = !user;
  element("mentionTitle").textContent = "メンション"; element("mentionBody").replaceChildren();
  const days = mentionDays(view.range, element("mentionFrom").value, element("mentionTo").value, Date.now());
  if (!days) { setStatus("mentionStatus", "開始日と終了日を指定してください。期間は5年までです。", "error"); return; }
  setStatus("mentionStatus", "集計しています。");
  const base = `${API_PREFIX}/workspaces/${encodeURIComponent(state.selectedWorkspaceId)}/mentions${user ? `/${encodeURIComponent(user)}` : ""}`;
  try {
    const result = await request(apiUrl(base, mentionQuery(days)), session);
    if (epoch !== view.epoch || !view.open) return;
    if (user) renderMentionDetail(result); else renderMentionOverview(result);
    setStatus("mentionStatus", periodLabel(days[0], days[1] - 1, Date.now()));
    element("mentionBody").scrollTop = 0;
    if (user) element("mentionTitle").focus();
  } catch (failure) {
    if (epoch === view.epoch && view.open && failure !== STALE_REQUEST) showFailure("mentionStatus", failure);
  }
}
function showMentions(open) {
  element("investigationPane").classList.toggle("shows-mentions", open);
  element("mentionView").hidden = !open;
  element("railMentions").classList.toggle("active", open);
}
// Only the people the server lists see the mention statistics; the server also
// refuses everyone else (docs/mention-stats.md).
function canViewMentions() { return state.me?.mention_stats === true; }
function updateMentionAccess() {
  const allowed = canViewMentions();
  if (!allowed) leaveMentions();
  element("railMentions").hidden = !allowed;
}
function openMentions() {
  if (!canViewMentions() || !hasSession() || !state.selectedWorkspaceId) return;
  closeMobilePanel(false);
  if (!ui.mentions.open) ui.mentions.scroll = element("messageList").scrollTop;
  ui.mentions.open = true; ui.mentions.user = null; showMentions(true);
  for (const id of ["homeView", "railFiles"]) element(id).classList.remove("active");
  void loadMentions(); element("mentionTitle").focus();
}
// Every way back to messages comes through here, and so does the end of a session.
function closeMentions() {
  if (!ui.mentions.open) return false;
  ui.mentions.open = false; ui.mentions.user = null; ui.mentions.epoch += 1;
  element("mentionBody").replaceChildren(); element("mentionTitle").textContent = "メンション";
  setStatus("mentionStatus", ""); element("mentionBack").hidden = true; showMentions(false);
  return true;
}
function leaveMentions() {
  if (!closeMentions()) return false;
  resetThreadView(); updateViewTabs(); element("messageList").scrollTop = ui.mentions.scroll;
  scheduleLiveRefresh();
  return true;
}
function updateViewTabs() {
  const files = ui.contentTab === "files";
  for (const [id, selected] of [["messagesTab", !files], ["filesTab", files]]) {
    element(id).classList.toggle("selected", selected); element(id).setAttribute("aria-selected", String(selected)); element(id).tabIndex = selected ? 0 : -1;
  }
  element("fileCount").textContent = String(new Set(state.messages.flatMap(m => validItems(m.files).map(f => f.id))).size);
  element("messageList").setAttribute("aria-label", files ? "添付ファイル（読込済みのメッセージ）" : "メッセージ一覧");
  element("homeView").classList.toggle("active", !files && !ui.mentions.open); element("railFiles").classList.toggle("active", files && !ui.mentions.open);
}
function setContentTab(tab) {
  if (!hasSession()) return;
  leaveMentions();
  resetThreadView(); ui.contentTab = tab; renderMessageList(); element("messageList").scrollTop = 0; updateJumpLatest();
}
function channelLabel(message) {
  const channel = state.channels.find(c => c.id === message.channel_id);
  return channel?.name ? `#${channel.name}` : "チャンネル名未取得";
}
// One context per state snapshot, shared by every card in a render. Server
// user_names take priority; names of loaded authors fill the remaining IDs.
// The version changes only when the names or channel labels actually change,
// so cards whose content is unchanged are reused on refresh.
let presentationCache = null, presentationVersion = 0;
function sameEntries(left, right) {
  return left.size === right.size && [...left].every(([key, value]) => right.get(key) === value);
}
function presentationContext() {
  const cache = presentationCache;
  if (cache && cache.messages === state.messages && cache.parent === state.threadParent
      && cache.replies === state.threadReplies && cache.channels === state.channels
      && cache.namesVersion === state.userNamesVersion && cache.workspace === state.selectedWorkspaceId
      && cache.emoji === state.customEmoji) return cache.context;
  const users = new Map();
  for (const item of [...state.messages, state.threadParent, ...state.threadReplies]) {
    if (item?.workspace_id !== state.selectedWorkspaceId) continue;
    const id = item.author?.slack_user_id, name = item.author?.display_name;
    if (typeof id === "string" && typeof name === "string" && name.trim()) users.set(id, name.trim());
  }
  for (const [id, name] of state.userNames) users.set(id, name);
  const channels = new Map(state.channels.map(c => [c.slack_channel_id, c.name]));
  const previous = cache?.context;
  const unchanged = previous && sameEntries(previous.users, users) && sameEntries(previous.channels, channels)
    && previous.emoji === state.customEmoji;
  const context = unchanged ? previous : { version: ++presentationVersion, users, channels, emoji: state.customEmoji };
  presentationCache = { messages: state.messages, parent: state.threadParent, replies: state.threadReplies, channels: state.channels,
    namesVersion: state.userNamesVersion, workspace: state.selectedWorkspaceId, emoji: state.customEmoji, context };
  return context;
}
function makeMessageTime(message, includeDate) {
  const time = node("time", "message-time"), date = messageDate(message);
  if (!date) { time.textContent = "時刻不明"; return time; }
  time.dateTime = date.toISOString();
  time.textContent = new Intl.DateTimeFormat("ja-JP", { ...(includeDate ? { year: "numeric", month: "2-digit", day: "2-digit" } : {}), hour: "2-digit", minute: "2-digit" }).format(date);
  time.title = `端末時刻: ${new Intl.DateTimeFormat("ja-JP", { dateStyle: "long", timeStyle: "medium" }).format(date)}`;
  time.setAttribute("aria-label", time.title); return time;
}
function makeProvenance(message) {
  const band = node("div", "provenance-band");
  for (const [label, value] of [["Slack投稿時刻（ts）", message.source?.ts], ["データ版", message.content_version], ["投稿者ID", message.author?.slack_user_id], ["SlackワークスペースID", message.source?.team_id], ["SlackチャンネルID", message.source?.channel_id]]) {
    if (typeof value !== "string") continue;
    const part = node("span", "", `${label} `); part.append(node("code", "", value)); band.append(part);
  }
  return band;
}
const isCanonicalUuid = value => typeof value === "string" && /^[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}$/.test(value);
function formatBytes(value) {
  if (!Number.isSafeInteger(value) || value < 0) return "サイズ不明";
  if (value < 1024) return `${formatCount(value)} B`;
  const units = ["KB", "MB", "GB"];
  let scaled = value / 1024, unit = 0;
  while (scaled >= 1024 && unit < units.length - 1) { scaled /= 1024; unit += 1; }
  return `${new Intl.NumberFormat("ja-JP", { maximumFractionDigits: 1 }).format(scaled)} ${units[unit]}`;
}
function attachmentUnavailableText(file) {
  if (file.state === "purged") return "削除されています";
  if (file.state === "failed" && typeof file.unavailable_reason === "string") return "Slack から取得できませんでした";
  return "まだ保存していません";
}
function makeAttachmentImage(url, name, row, button) {
  const image = node("img", "attachment-image");
  image.alt = name; image.decoding = "async"; image.referrerPolicy = "no-referrer";
  const preview = node("span", "attachment-preview");
  const failure = node("span", "attachment-meta attachment-error", "画像を読み込めませんでした");
  row.querySelector(".attachment-error")?.remove();
  button.disabled = true;
  image.addEventListener("load", () => { button.hidden = true; }, { once: true });
  image.addEventListener("error", () => { preview.remove(); button.disabled = false; row.append(failure); }, { once: true });
  image.src = url; preview.append(image); row.append(preview);
}
// Content comes only from the authenticated file route of the shown message.
// Images are requested when the reader asks for them, never on render.
function makeAttachmentActions(file, message, name, row) {
  const delivery = file.delivery;
  if (delivery !== "inline" && delivery !== "download") return node("span", "attachment-meta", attachmentUnavailableText(file));
  if (!hasSession() || message?.workspace_id !== state.selectedWorkspaceId || !isCanonicalUuid(message?.workspace_id) || !isCanonicalUuid(file.id)) {
    return node("span", "attachment-meta", "ダウンロードできません");
  }
  const url = `${API_PREFIX}/workspaces/${message.workspace_id}/files/${file.id}/content`;
  const actions = node("span", "attachment-actions");
  if (delivery === "inline") {
    const show = node("button", "message-action", "画像を表示"); show.type = "button";
    show.setAttribute("aria-label", `画像を表示: ${name}`);
    show.addEventListener("click", () => { if (hasSession()) makeAttachmentImage(url, name, row, show); });
    actions.append(show);
  }
  const kind = previewKind(file);
  if (kind && Number.isSafeInteger(file.size) && file.size >= 0 && file.size <= PREVIEW_MAX_BYTES[kind]) {
    const open = node("button", "message-action attachment-preview-open", "プレビュー"); open.type = "button";
    open.setAttribute("aria-label", `プレビュー: ${name}`);
    open.addEventListener("click", () => void openPreview(url, name, kind, message.workspace_id));
    actions.append(open);
  }
  const link = node("a", "message-action attachment-download", "ダウンロード");
  link.href = url; link.download = ""; link.referrerPolicy = "no-referrer";
  link.setAttribute("aria-label", `ダウンロード: ${name}`);
  actions.append(link);
  return actions;
}
// Attachment preview. Attachments are untrusted: bytes become either a PDF blob
// for the browser's viewer or text nodes. Nothing in a file is run or fetched.
const PREVIEW_MAX_BYTES = Object.freeze({ pdf: 20 * 1024 * 1024, markdown: 1024 * 1024, table: 1024 * 1024, text: 1024 * 1024 });
const PREVIEW_TIMEOUT_MS = 120_000;
const PREVIEW_TOO_LARGE = Symbol("preview too large");
const PREVIEW_EXTENSIONS = new Map([
  ["pdf", "pdf"], ["md", "markdown"], ["markdown", "markdown"], ["csv", "table"], ["tsv", "table"],
  ...["txt", "text", "log", "json", "yaml", "yml", "toml", "ini", "conf", "xml", "sql", "tex", "py", "rb", "js", "ts", "sh", "ps1", "bat", "c", "h", "cpp", "java", "rs", "go"].map(extension => [extension, "text"]),
]);
const PREVIEW_TYPES = new Map([
  ["application/pdf", "pdf"], ["text/markdown", "markdown"], ["text/csv", "table"], ["text/tab-separated-values", "table"], ["application/json", "text"],
]);
// Word, Excel and PowerPoint files are never previewed, whatever type was reported for them.
const PREVIEW_EXCLUDED = /\.(?:docx?|docm|xlsx?|xlsm|pptx?|pptm|rtf)$/i;
function previewKind(file) {
  const name = typeof file.name === "string" ? file.name.trim().toLowerCase() : "";
  const extension = name.includes(".") ? name.slice(name.lastIndexOf(".") + 1) : "";
  if (PREVIEW_EXTENSIONS.has(extension)) return PREVIEW_EXTENSIONS.get(extension);
  if (PREVIEW_EXCLUDED.test(name)) return null;
  const type = typeof file.mime_type === "string" ? file.mime_type.split(";")[0].trim().toLowerCase() : "";
  if (PREVIEW_TYPES.has(type)) return PREVIEW_TYPES.get(type);
  return type.startsWith("text/") && type !== "text/rtf" ? "text" : null;
}
// UTF-8, then Shift_JIS for Japanese files such as CSV exports. Null when neither fits.
function decodePreviewText(bytes) {
  for (const encoding of ["utf-8", "shift_jis"]) {
    try {
      const text = new TextDecoder(encoding, { fatal: true }).decode(bytes);
      return text.includes("\u0000") ? null : text;
    } catch { /* Try the next encoding. */ }
  }
  return null;
}
function safeLinkAddress(address) {
  try {
    const url = new URL(address);
    return ["http:", "https:"].includes(url.protocol) && !url.username && !url.password ? url.href : null;
  } catch { return null; }
}
// A small Markdown subset. HTML stays literal text, images are never loaded, and
// only absolute http(s) links become links. Every repetition excludes its own
// opening character or is bounded, so long hostile lines stay fast.
function markdownInline(target, text, depth = 0) {
  const pattern = /\\([\\`*_{}[\]()#+\-.!|>~])|`([^`\n]+)`|!\[([^[\]\n]{0,500})\]\([^()\s]{0,2000}(?:[ \t]{1,8}"[^"\n]{0,200}")?\)|\[([^[\]\n]{1,500})\]\(([^()\s]{1,2000})(?:[ \t]{1,8}"[^"\n]{0,200}")?\)|<(https?:\/\/[^<>\s]{1,2000})>|\*\*([^*\n]{1,2000})\*\*|~~([^~\n]{1,2000})~~|\*([^*\s][^*\n]{0,2000})\*/g;
  let offset = 0, pending = "";
  // Adjacent text is joined into one node: very many small nodes stall WebKit.
  const literal = value => { pending += value; };
  const flush = () => { if (pending) target.append(document.createTextNode(pending)); pending = ""; };
  const wrap = (tag, content) => { const element = node(tag); if (depth < 3) markdownInline(element, content, depth + 1); else element.textContent = content; return element; };
  const anchor = (address, label) => {
    const href = safeLinkAddress(address);
    if (!href) return null;
    const link = node("a", "message-link", label); link.href = href; link.target = "_blank"; link.rel = "noopener noreferrer"; link.referrerPolicy = "no-referrer"; link.title = href;
    return link;
  };
  for (const match of text.matchAll(pattern)) {
    literal(text.slice(offset, match.index));
    const [token, escaped, code, image, label, address, bare, strong, strike, emphasis] = match;
    if (escaped !== undefined) literal(escaped);
    else {
      const result = code !== undefined ? node("code", "message-inline-code", code)
        : image !== undefined ? node("span", "markdown-image", `［画像: ${image || "説明なし"}］`)
        : label !== undefined ? anchor(address, label)
        : bare !== undefined ? anchor(bare, bare)
        : strong !== undefined ? wrap("strong", strong)
        : strike !== undefined ? wrap("s", strike) : wrap("em", emphasis);
      if (result) { flush(); target.append(result); } else literal(token);
    }
    offset = match.index + token.length;
  }
  literal(text.slice(offset)); flush();
}
const MARKDOWN_FENCE = /^ {0,3}(```|~~~)/;
const MARKDOWN_HEADING = /^ {0,3}(#{1,6})(?:[ \t]+(.*))?$/s;
const MARKDOWN_RULE = /^ {0,3}([-*_])(?:[ \t]*\1){2,}[ \t]*$/;
const MARKDOWN_ITEM = /^([ \t]*)([-*+]|\d{1,9}[.)])[ \t]+(.*)$/s;
const MARKDOWN_QUOTE = /^ {0,3}>/;
const markdownCells = line => line.trim().replace(/^\||\|$/g, "").split("|").map(cell => cell.trim());
function markdownTableStart(lines, at) {
  if (!lines[at].includes("|") || !lines[at + 1]?.includes("-")) return false;
  const head = markdownCells(lines[at]), rule = markdownCells(lines[at + 1]);
  return head.length <= 100 && head.length === rule.length && rule.every(cell => /^:?-+:?$/.test(cell));
}
function markdownBlocks(target, lines, depth = 0) {
  const startsBlock = at => MARKDOWN_FENCE.test(lines[at]) || MARKDOWN_HEADING.test(lines[at]) || MARKDOWN_RULE.test(lines[at])
    || MARKDOWN_ITEM.test(lines[at]) || MARKDOWN_QUOTE.test(lines[at]) || markdownTableStart(lines, at);
  const withBreaks = (element, parts) => parts.forEach((part, index) => { if (index) element.append(node("br")); markdownInline(element, part); });
  let at = 0;
  while (at < lines.length) {
    const line = lines[at];
    if (!line.trim()) { at += 1; continue; }
    const fence = line.match(MARKDOWN_FENCE), heading = line.match(MARKDOWN_HEADING);
    if (fence) {
      const code = [];
      for (at += 1; at < lines.length && !lines[at].trimStart().startsWith(fence[1]); at += 1) code.push(lines[at]);
      at += 1;
      const block = node("pre", "message-code-block"); block.append(node("code", "", code.join("\n"))); target.append(block);
    } else if (heading) {
      const level = heading[1].length, title = node(`h${Math.min(6, level + 2)}`, `markdown-heading markdown-level-${level}`);
      markdownInline(title, heading[2] || ""); target.append(title); at += 1;
    } else if (MARKDOWN_RULE.test(line)) { target.append(node("hr")); at += 1; }
    else if (MARKDOWN_QUOTE.test(line) && depth < 4) {
      const quoted = [];
      for (; at < lines.length && MARKDOWN_QUOTE.test(lines[at]); at += 1) quoted.push(lines[at].replace(/^ {0,3}> ?/, ""));
      const quote = node("blockquote", "message-quote"); markdownBlocks(quote, quoted, depth + 1); target.append(quote);
    } else if (markdownTableStart(lines, at)) {
      const table = node("table"), head = node("thead"), body = node("tbody"), columns = markdownCells(line).length;
      const row = (tag, cells) => { const result = node("tr"); for (let index = 0; index < columns; index += 1) { const cell = node(tag); markdownInline(cell, cells[index] || ""); result.append(cell); } return result; };
      head.append(row("th", markdownCells(line)));
      for (at += 2; at < lines.length && lines[at].includes("|"); at += 1) body.append(row("td", markdownCells(lines[at])));
      table.append(head, body); const scroll = node("div", "markdown-table"); scroll.append(table); target.append(scroll);
    } else if (MARKDOWN_ITEM.test(line)) {
      const open = [];
      for (; at < lines.length; at += 1) {
        const item = lines[at].match(MARKDOWN_ITEM);
        if (!item) {
          // An indented line continues the previous item.
          if (!lines[at].trim() || !/^[ \t]/.test(lines[at])) break;
          const last = open[open.length - 1].list.lastElementChild; last.append(node("br")); markdownInline(last, lines[at].trim()); continue;
        }
        const indent = item[1].replace(/\t/g, "    ").length, tag = /\d/.test(item[2]) ? "ol" : "ul";
        while (open.length > 1 && indent < open[open.length - 1].indent) open.pop();
        let current = open[open.length - 1];
        // Nesting stops at six levels, so hostile indentation cannot build a deep tree.
        const deeper = Boolean(current) && indent > current.indent && open.length < 6;
        if (!current || deeper || current.tag !== tag) {
          const list = node(tag); if (tag === "ol") list.start = Number.parseInt(item[2], 10);
          if (current && !deeper) open.pop();
          (open.length ? open[open.length - 1].list.lastElementChild : target).append(list);
          current = { indent, tag, list }; open.push(current);
        }
        const entry = node("li"), task = item[3].match(/^\[([ xX])\][ \t]+(.*)$/s);
        markdownInline(entry, task ? `${task[1] === " " ? "☐" : "☑"} ${task[2]}` : item[3]); current.list.append(entry);
      }
    } else {
      const text = [line];
      for (at += 1; at < lines.length && lines[at].trim() && !startsBlock(at); at += 1) text.push(lines[at]);
      const paragraph = node("p"); withBreaks(paragraph, text); target.append(paragraph);
    }
  }
}
function renderMarkdown(text) {
  const result = node("div", "markdown-body");
  markdownBlocks(result, text.replace(/\r\n?/g, "\n").split("\n"));
  return result;
}
function releasePreviewPdf() {
  if (preview.pdfUrl) URL.revokeObjectURL(preview.pdfUrl);
  preview.pdfUrl = null;
}
function closePreview() {
  preview.token += 1; preview.controller?.abort(); preview.controller = null;
  const dialog = element("previewDialog");
  if (dialog.open) dialog.close();
  element("previewBody").replaceChildren(); element("previewName").textContent = ""; setStatus("previewStatus", "");
}
// Reads the content of one attachment, stopping as soon as it passes the limit.
async function requestContent(path, epoch, limit, controller) {
  if (!currentSession(epoch)) throw STALE_REQUEST;
  state.controllers.add(controller);
  const deadline = window.setTimeout(() => controller.abort(), PREVIEW_TIMEOUT_MS);
  try {
    const response = await fetch(path, { method: "GET", credentials: "same-origin", mode: "same-origin", cache: "no-store",
      redirect: "error", referrerPolicy: "no-referrer", signal: controller.signal });
    if (!currentSession(epoch)) throw STALE_REQUEST;
    if (response.status === 401) { expireSession(); throw STALE_REQUEST; }
    if (!response.ok) throw new ApiFailure(response.status);
    if (Number(response.headers.get("content-length")) > limit) { controller.abort(); throw PREVIEW_TOO_LARGE; }
    const reader = response.body.getReader(), chunks = [];
    let size = 0;
    for (;;) {
      const { done, value } = await reader.read();
      if (done) break;
      size += value.byteLength;
      if (size > limit) { controller.abort(); throw PREVIEW_TOO_LARGE; }
      chunks.push(value);
    }
    if (!currentSession(epoch)) throw STALE_REQUEST;
    const bytes = new Uint8Array(size);
    let offset = 0;
    for (const chunk of chunks) { bytes.set(chunk, offset); offset += chunk.byteLength; }
    return bytes;
  } catch (failure) {
    if (!currentSession(epoch) || failure === STALE_REQUEST) throw STALE_REQUEST;
    throw failure === PREVIEW_TOO_LARGE || failure instanceof ApiFailure ? failure : new ApiFailure(0);
  } finally { window.clearTimeout(deadline); state.controllers.delete(controller); }
}
function showPdf(bytes) {
  const status = message => setStatus("previewStatus", message, "error");
  // The header may follow a few bytes of other data.
  if (!new TextDecoder("latin1").decode(bytes.subarray(0, 1024)).includes("%PDF-")) { status("PDFとして表示できません。"); return; }
  releasePreviewPdf();
  preview.pdfUrl = URL.createObjectURL(new Blob([bytes], { type: "application/pdf" }));
  // Browsers may refuse a new tab once the content took a while to arrive; the link then opens it.
  const opened = window.open(preview.pdfUrl, "_blank");
  if (opened) { opened.opener = null; closePreview(); return; }
  const link = node("a", "button button-primary preview-pdf-link", "PDFを開く");
  link.href = preview.pdfUrl; link.target = "_blank"; link.rel = "noopener";
  setStatus("previewStatus", ""); element("previewBody").replaceChildren(link);
}
async function openPreview(url, name, kind, workspaceId) {
  if (!hasSession() || workspaceId !== state.selectedWorkspaceId) return;
  closePreview();
  const token = preview.token, controller = new AbortController();
  preview.controller = controller;
  element("previewName").textContent = name; setStatus("previewStatus", "読み込んでいます。");
  element("previewDialog").showModal();
  try {
    const bytes = await requestContent(url, state.sessionEpoch, PREVIEW_MAX_BYTES[kind], controller);
    if (token !== preview.token) return;
    if (kind === "pdf") { showPdf(bytes); return; }
    const text = decodePreviewText(bytes);
    if (text === null) { setStatus("previewStatus", "テキストとして読み取れないため、表示できません。", "error"); return; }
    setStatus("previewStatus", text ? "" : "中身がありません。");
    element("previewBody").replaceChildren(kind === "markdown" ? renderMarkdown(text) : node("pre", kind === "table" ? "preview-text is-table" : "preview-text", text));
    element("previewBody").scrollTop = 0;
  } catch (failure) {
    if (token !== preview.token || failure === STALE_REQUEST) return;
    setStatus("previewStatus", failure === PREVIEW_TOO_LARGE ? "大きいため、プレビューできません。" : failureText(failure), "error");
  }
}
// Why an attachment has no content. A stored label is more exact than the
// parser's reason.
function unresolvedAttachmentText(file) {
  const labels = new Map([["free_plan_hidden", "無料プランで非表示のファイル"], ["quarantined", "正しく取得できなかったファイル"],
    ["hidden_by_limit", "無料プランで非表示のファイル"], ["tombstoned", "Slack で削除されたファイル"], ["deleted", "Slack で削除されたファイル"],
    ["access_limited", "アクセスが制限されたファイル"]]);
  return labels.get(file.availability) || labels.get(file.reason) || "情報がないファイル";
}
function makeAttachmentList(files, unresolved = false, message = null) {
  const list = node("ul", "attachment-list");
  for (const item of files) {
    const file = item && typeof item === "object" ? item : {};
    const row = node("li", `attachment-row${unresolved ? " unresolved-attachment-row" : ""}`);
    const named = typeof file.name === "string" && Boolean(file.name.trim());
    if (unresolved) {
      // Without a name the label is the whole card.
      const text = unresolvedAttachmentText(file);
      const details = node("span", "attachment-name", named ? file.name : text);
      if (named) details.append(node("span", "attachment-meta", text));
      row.append(details);
    } else {
      const name = named ? file.name : "名称不明";
      const details = node("span", "attachment-name", name);
      details.append(node("span", "attachment-meta", `${formatBytes(file.size)} · ${typeof file.mime_type === "string" ? file.mime_type : "種類不明"}`));
      row.append(details);
      row.append(makeAttachmentActions(file, message, name, row));
    }
    list.append(row);
  }
  return list;
}
// One chip per emoji, as Slack shows them. A custom emoji without a stored image
// shows its name. The title lists who reacted, by the names in the response.
function reactionPeople(reaction, users) {
  const ids = Array.isArray(reaction.users) ? reaction.users : [];
  const names = ids.map(id => users.get(id)).filter(Boolean);
  const others = reaction.count - names.length;
  if (others <= 0) return names.join("、");
  return names.length ? `${names.join("、")}、ほか ${formatCount(others)} 人` : `名前未取得の ${formatCount(others)} 人`;
}
function reactionEmoji(name, context) {
  const text = () => node("span", "reaction-name", `:${name}:`);
  const standard = window.SlackEmoji?.lookup(name);
  if (standard) return node("span", "reaction-emoji", standard);
  const found = context.emoji?.(name);
  // The chip's own title names who reacted, so the emoji sets none.
  return (found && window.SlackMessageRenderer?.emojiNode(document, found, `:${name}:`,
    { className: "reaction-emoji", title: false, fallback: text })) || text();
}
function makeReactionList(reactions) {
  const list = node("ul", "reaction-list"), context = presentationContext(), users = context.users;
  list.setAttribute("aria-label", "リアクション");
  for (const reaction of reactions) {
    if (!reaction || typeof reaction.name !== "string" || !Number.isSafeInteger(reaction.count) || reaction.count < 1) continue;
    const label = `:${reaction.name}:`;
    const people = reactionPeople(reaction, users), count = formatCount(reaction.count);
    const chip = node("li", "reaction");
    chip.title = `${people}\n${label}`; chip.tabIndex = 0;
    chip.setAttribute("aria-label", `${label} ${count} 件: ${people}`);
    chip.append(reactionEmoji(reaction.name, context), node("span", "reaction-count", count));
    list.append(chip);
  }
  return list;
}
function storedReplyCount(message) {
  const count = message?.thread?.stored_reply_count;
  return Number.isSafeInteger(count) && count >= 0 ? count : null;
}
function updateThreadButton(button, message) {
  const count = storedReplyCount(message), label = count === null ? "スレッドを見る" : `スレッドを見る（${formatCount(count)} 件）`;
  if (button.textContent !== label) button.textContent = label;
  // Nothing is offered without a stored reply.  The button stays in the card, so
  // that a refresh can show it once a reply is stored.
  button.hidden = count === 0;
}
function messageSignature(message, options) {
  const { thread, ...content } = message;
  return JSON.stringify([content, options, presentationContext().version]);
}
function makeMessageAvatar(message, name, thread) {
  const avatar = node("span", "message-avatar", Array.from(name).slice(0, 2).join("") || "?");
  avatar.setAttribute("aria-hidden", "true");
  if (!hasSession() || element("archiveView").hidden || message.workspace_id !== state.selectedWorkspaceId
      || !isCanonicalUuid(message.workspace_id) || !isCanonicalUuid(message.id)) return avatar;
  // Only the authenticated message-scoped cache endpoint supplies image bytes.
  // Keep initials visible until decoding succeeds; a missing image is not retried.
  const image = node("img", "message-avatar-image");
  image.alt = ""; image.width = 36; image.height = 36;
  image.loading = thread ? "eager" : "lazy"; image.decoding = "async"; image.referrerPolicy = "no-referrer";
  image.addEventListener("load", () => image.classList.add("is-loaded"), { once: true });
  image.addEventListener("error", () => image.remove(), { once: true });
  image.src = `${API_PREFIX}/workspaces/${message.workspace_id}/messages/${message.id}/avatar`;
  avatar.append(image); return avatar;
}
// The sender's avatar, name and posting time at the top of a card.
function makeMessageSender(message, { thread = false, includeDate = false, showChannel = false } = {}) {
  const name = typeof message.author?.display_name === "string" ? message.author.display_name.trim() : "";
  const avatar = makeMessageAvatar(message, name, thread);
  const header = node("header", "message-heading"), author = node("p", "message-author", name || "名前未取得");
  if (!name) author.title = "表示名は未保存です。投稿者IDはメッセージ情報で確認できます。";
  header.append(author, makeMessageTime(message, includeDate));
  if (showChannel) header.append(node("span", "message-channel", channelLabel(message)));
  return [avatar, header];
}
function makeMessageBody(message) {
  const body = node("div", "message-text"), text = typeof message.body?.text === "string" ? message.body.text : "";
  if (message.body?.format === "slack_mrkdwn" && window.SlackMessageRenderer) body.append(window.SlackMessageRenderer.render(document, text, presentationContext()));
  else body.textContent = text;
  return body;
}
function makeMessageCard(message, options = {}) {
  const card = node("article", "message-card"); card.dataset.messageId = message.id;
  card.classList.toggle("is-thread-selected", message.id === state.threadMessageId);
  const sender = makeMessageSender(message, { thread: options.allowThread === false,
    includeDate: options.showChannel || options.allowThread === false, showChannel: options.showChannel });
  const body = makeMessageBody(message);
  if (options.highlight) highlightMatches(body, options.highlight);
  const record = node("details", "message-record"); record.append(node("summary", "", "メッセージ情報"), makeProvenance(message));
  card.append(...sender, body, record);
  if (Array.isArray(message.files) && message.files.length) card.append(makeAttachmentList(message.files, false, message));
  if (Array.isArray(message.unresolved_files) && message.unresolved_files.length) card.append(makeAttachmentList(message.unresolved_files, true));
  if (Array.isArray(message.reactions) && message.reactions.length) card.append(makeReactionList(message.reactions));
  if (options.allowThread !== false) {
    const actions = node("div", "message-actions"), button = node("button", "message-action"); button.type = "button";
    button.dataset.threadButton = "true"; updateThreadButton(button, message);
    button.addEventListener("click", () => void openThread(state.messages.find(m => m.id === message.id) || message, button));
    actions.append(button); card.append(actions);
  }
  cardEvidence.set(card, messageSignature(message, options)); return card;
}
// Folds one character at a time, like the server's ILIKE: case is ignored,
// full and half width stay different. `starts` and `ends` map each folded unit
// back to the original, because lowercasing can change the length.
function foldForSearch(text) {
  let folded = "", offset = 0;
  const starts = [], ends = [];
  for (const character of text) {
    const lower = character.toLowerCase(), end = offset + character.length;
    for (let index = 0; index < lower.length; index += 1) { starts.push(offset); ends.push(end); }
    folded += lower; offset = end;
  }
  return { folded, starts, ends };
}
// Marks every match in the rendered text. Existing text nodes are split and
// wrapped, so no markup is ever parsed. A match may span adjacent nodes of one
// line, such as an emphasized part, but never two lines.
function highlightMatches(root, query) {
  const needle = foldForSearch(query).folded;
  if (!needle) return;
  const LINES = "div, blockquote, pre";
  const runs = [];
  let run = null;
  const walk = parent => {
    for (const child of parent.childNodes) {
      if (child.nodeType === 3) {
        if (!run) { run = []; runs.push(run); }
        run.push(child);
      } else if (child.nodeName === "BR") run = null;
      else {
        const line = child.matches(LINES);
        if (line) run = null;
        walk(child);
        if (line) run = null;
      }
    }
  };
  walk(root);
  for (const nodes of runs) {
    const { folded, starts, ends } = foldForSearch(nodes.map(item => item.data).join(""));
    const ranges = [];
    for (let at = folded.indexOf(needle); at !== -1; at = folded.indexOf(needle, at + needle.length)) {
      ranges.push([starts[at], ends[at + needle.length - 1]]);
    }
    if (!ranges.length) continue;
    let base = 0, first = 0;
    for (const item of nodes) {
      const length = item.data.length, end = base + length, pieces = [];
      let cursor = 0;
      while (first < ranges.length && ranges[first][1] <= base) first += 1;
      for (let index = first; index < ranges.length && ranges[index][0] < end; index += 1) {
        const from = Math.max(ranges[index][0] - base, cursor), to = Math.min(ranges[index][1] - base, length);
        if (to <= from) continue;
        if (from > cursor) pieces.push(document.createTextNode(item.data.slice(cursor, from)));
        pieces.push(node("mark", "search-match", item.data.slice(from, to))); cursor = to;
      }
      if (pieces.length) {
        if (cursor < length) pieces.push(document.createTextNode(item.data.slice(cursor)));
        item.replaceWith(...pieces);
      }
      base = end;
    }
  }
}
function reusableCard(message, options, previous) {
  const old = previous.get(message.id);
  if (old && cardEvidence.get(old) === messageSignature(message, options)) {
    const button = old.querySelector("[data-thread-button]"); if (button) updateThreadButton(button, message);
    old.classList.toggle("is-thread-selected", message.id === state.threadMessageId); return old;
  }
  const card = makeMessageCard(message, options);
  if (old?.querySelector(".message-record")?.open) card.querySelector(".message-record").open = true;
  return card;
}
function reconcileRows(container, rows, incremental) {
  if (!incremental) { container.replaceChildren(...rows); return; }
  const retained = new Set(rows); let next = container.firstChild;
  for (const row of rows) { if (row === next) next = next.nextSibling; else container.insertBefore(row, next); }
  for (const child of [...container.childNodes]) if (!retained.has(child)) child.remove();
}
// Replies carry the time of their thread's first message.
const isThreadReply = message => typeof message.source?.thread_ts === "string" && message.source.thread_ts !== message.source.ts;
function scrollToCard(list, card) {
  const room = Math.max(0, (list.clientHeight - card.offsetHeight) / 2);
  list.scrollTop += card.getBoundingClientRect().top - list.getBoundingClientRect().top - room;
}
const cardOf = (list, id) => [...list.querySelectorAll(".message-card")].find(card => card.dataset.messageId === id);
// Shows a top-level message in the message tab and marks it.
function showMessage(id) {
  setContentTab("messages");
  const list = element("messageList"), card = cardOf(list, id);
  if (!card) return;
  card.classList.add("is-jump-target"); card.tabIndex = -1; card.focus({ preventScroll: true });
  scrollToCard(list, card); updateJumpLatest();
}
async function showReply(message, trigger) {
  const opening = openThread(message, trigger), thread = state.threadEpoch;
  await opening;
  if (thread !== state.threadEpoch) return;
  // A reply beyond the first page is not loaded yet, so the thread stays at its top.
  const view = element("threadView"), card = cardOf(view, message.id);
  if (card) scrollToCard(view.closest(".thread-section"), card);
}
function makeFileCard(message, files, unresolved, previous) {
  const signature = messageSignature(message, { fileCard: files.map(file => file.id) }), old = previous.get(message.id);
  if (old && cardEvidence.get(old) === signature) { old.classList.toggle("is-thread-selected", message.id === state.threadMessageId); return old; }
  const card = node("article", "message-card files-card"); card.dataset.messageId = message.id;
  card.classList.toggle("is-thread-selected", message.id === state.threadMessageId);
  card.append(...makeMessageSender(message, { includeDate: true, showChannel: true }));
  if (typeof message.body?.text === "string" && message.body.text.trim()) card.append(makeMessageBody(message));
  if (files.length) card.append(makeAttachmentList(files, false, message));
  if (unresolved.length) card.append(makeAttachmentList(unresolved, true));
  const reply = isThreadReply(message), actions = node("div", "message-actions");
  const open = node("button", "message-action", reply ? "スレッドを開く" : "メッセージを開く"); open.type = "button";
  open.dataset.openMessage = reply ? "thread" : "message";
  open.addEventListener("click", () => {
    if (reply) void showReply(state.messages.find(m => m.id === message.id) || message, open);
    else showMessage(message.id);
  });
  actions.append(open); card.append(actions);
  cardEvidence.set(card, signature); return card;
}
function renderMessageList(incremental = false) {
  updateViewTabs();
  const list = element("messageList"), rows = [];
  const previous = new Map(incremental ? [...list.querySelectorAll(".message-card")].map(card => [card.dataset.messageId, card]) : []);
  if (ui.contentTab === "files") {
    const seen = new Set();
    for (const message of state.messages) {
      const files = validItems(message.files).filter(file => { if (seen.has(file.id)) return false; seen.add(file.id); return true; });
      const unresolved = Array.isArray(message.unresolved_files) ? message.unresolved_files : [];
      if (!files.length && !unresolved.length) continue;
      rows.push(makeFileCard(message, files, unresolved, previous));
    }
  } else {
    let previousDay = null;
    const dividers = new Map(incremental ? [...list.querySelectorAll(".day-divider")].map(item => [item.textContent, item]) : []);
    for (const message of state.resultKind === "timeline" ? chronologicalMessages(state.messages) : state.messages) {
      if (state.resultKind === "timeline") {
        const date = messageDate(message), day = date ? new Intl.DateTimeFormat("ja-JP", { year: "numeric", month: "long", day: "numeric", weekday: "short" }).format(date) : "時刻不明";
        if (day !== previousDay) { const divider = dividers.get(day) || node("p", "day-divider"); if (!dividers.has(day)) divider.append(node("span", "", day)); rows.push(divider); previousDay = day; }
      }
      const highlight = state.resultKind === "search" && state.searchRequest?.mode === "literal" ? state.searchRequest.query : undefined;
      rows.push(reusableCard(message, { showChannel: state.resultKind === "search", highlight }, previous));
    }
  }
  if (rows.length) reconcileRows(list, rows, incremental);
  else emptyMessage("messageList", ui.contentTab === "files" ? "読み込んだメッセージに添付ファイルはありません。" : state.resultKind === "timeline" && !state.recentOpen && state.recentCutoff ? "3か月より前のメッセージはありません。" : "表示できるメッセージはありません。");
  window.requestAnimationFrame(updateJumpLatest);
}

function showSearch(filters = false) {
  if (!hasSession()) return;
  if (element("sessionDialog").open) element("sessionDialog").close(); closeMobilePanel(false);
  leaveMentions();
  element("searchForm").hidden = false; if (filters) element("searchFilters").open = true; element("searchQuery").focus();
}
async function submitSearch(event) {
  event?.preventDefault();
  if (!hasSession() || !state.selectedWorkspaceId) return;
  const query = element("searchQuery").value;
  if (!query.trim()) { setStatus("resultsMeta", "検索キーワードを入力してください。", "error"); return; }
  const dateValue = id => { const value = element(id).value; return value ? new Date(value) : null; };
  const from = dateValue("fromTime"), to = dateValue("toTime");
  if ((from && Number.isNaN(from.getTime())) || (to && Number.isNaN(to.getTime())) || (from && to && from >= to)) { setStatus("resultsMeta", "開始時刻は終了時刻より前にしてください。", "error"); return; }
  state.viewEpoch += 1; stopLiveRefresh(); resetThreadView(); state.resultKind = "search";
  state.searchRequest = { query, mode: element("searchMode").value === "semantic" ? "semantic" : "literal", channel_ids: element("channelOnly").checked && state.selectedChannelId ? [state.selectedChannelId] : [], sender_ids: [], from: from?.toISOString() || null, to: to?.toISOString() || null, limit: 20 };
  state.searchCursor = null; state.timelineCursor = null; state.messages = []; state.resultsLoading = false;
  element("mainTitle").textContent = "検索結果"; setStatus("liveUpdateStatus", "");
  renderChannelList();
  await runSearchPage(false);
}
async function runSearchPage(nextPage) {
  if (!hasSession() || !state.searchRequest || state.resultsLoading) return;
  const epoch = state.sessionEpoch, view = state.viewEpoch, workspace = state.selectedWorkspaceId;
  state.resultsLoading = true;
  const query = { ...state.searchRequest, channel_ids: [...state.searchRequest.channel_ids], cursor: nextPage ? state.searchCursor : null };
  if (!nextPage) { state.messages = []; emptyMessage("messageList", "検索しています。"); }
  setStatus("resultsMeta", "検索しています。"); renderResultsControls();
  try {
    const result = await request(`${API_PREFIX}/workspaces/${encodeURIComponent(workspace)}/search`, epoch, { method: "POST", body: query });
    if (!currentView(epoch, view)) return;
    mergeUserNames(result);
    const messages = validItems(Array.isArray(result.items) ? result.items.map(hit => hit?.message) : []);
    state.messages = mergeMessages(nextPage ? state.messages : [], messages); state.searchCursor = typeof result.next_cursor === "string" ? result.next_cursor : null;
    const viewport = nextPage ? captureViewport() : null; renderMessageList(); if (nextPage) restoreViewport(viewport); else element("messageList").scrollTop = 0;
    setStatus("resultsMeta", `${query.mode === "semantic" ? "意味検索" : "文字列検索"} · ${formatCount(state.messages.length)} 件${result.partial === true ? " · 一部の結果" : ""}`);
  } catch (failure) {
    if (currentView(epoch, view) && failure !== STALE_REQUEST) {
      showFailure("resultsMeta", failure); if (!nextPage) emptyMessage("messageList", "条件を確認して、検索を再試行してください。");
      if (failure.status === 409) state.searchCursor = null;
    }
  } finally { if (currentView(epoch, view)) { state.resultsLoading = false; renderResultsControls(); scheduleLiveRefresh(); } }
}
async function refreshResults() {
  if (!hasSession() || state.resultsLoading) return;
  state.viewEpoch += 1; stopLiveRefresh();
  if (state.resultKind === "search") { state.searchCursor = null; await runSearchPage(false); }
  else { resetRecentWindow(); await loadTimeline(false); }
}
function syncThreadParent(parent) {
  if (!parent || parent.workspace_id !== state.selectedWorkspaceId) return;
  state.messages = state.messages.map(message => message.id === parent.id && message.channel_id === parent.channel_id ? { ...message, thread: parent.thread } : message);
  for (const card of element("messageList").querySelectorAll(".message-card")) {
    if (card.dataset.messageId === parent.id) { const button = card.querySelector("[data-thread-button]"); if (button) updateThreadButton(button, parent); }
  }
}
function updateThreadSelection() {
  for (const card of element("messageList").querySelectorAll(".message-card")) card.classList.toggle("is-thread-selected", card.dataset.messageId === state.threadMessageId);
  applyPanelWidths();
}
function renderThreadControls() {
  element("refreshThread").hidden = !state.threadMessageId; element("refreshThread").disabled = state.threadLoading;
  element("moreReplies").hidden = !state.threadCursor; element("moreReplies").disabled = state.threadLoading;
  element("threadView").setAttribute("aria-busy", String(state.threadLoading));
}
function renderThreadView(incremental = false) {
  const view = element("threadView"), rows = [];
  const previous = new Map(incremental ? [...view.querySelectorAll(".message-card")].map(card => [card.dataset.messageId, card]) : []);
  if (state.threadParentMissing) rows.push(node("p", "parent-missing-note", "親メッセージは保存されていません。閲覧可能な返信を表示しています。"));
  else if (state.threadParent) rows.push(node("p", "eyebrow", "親メッセージ"), reusableCard(state.threadParent, { allowThread: false }, previous));
  if (state.threadReplies.length) {
    const total = storedReplyCount(state.threadParent);
    rows.push(node("p", "eyebrow", `返信 · ${formatCount(state.threadReplies.length)} 件を表示${total !== null && total > state.threadReplies.length ? ` / 保存済み ${formatCount(total)} 件` : ""}`));
    rows.push(...chronologicalMessages(state.threadReplies).map(reply => reusableCard(reply, { allowThread: false }, previous)));
  } else if (state.threadParent) rows.push(node("p", "quiet-empty", "保存された返信はありません。"));
  if (rows.length) reconcileRows(view, rows, incremental); else emptyMessage("threadView", "スレッドを表示できません。");
  element("threadCount").textContent = String(state.threadReplies.length); renderThreadControls();
}
async function openThread(message, trigger) {
  if (!hasSession() || message.workspace_id !== state.selectedWorkspaceId) return;
  resetThreadView(); stopLiveRefresh(); state.threadMessageId = message.id;
  ui.threadTrigger = trigger; element("threadContext").textContent = `${channelLabel(message)} · 保存済みの親メッセージと返信`;
  emptyMessage("threadView", "スレッドを読み込んでいます。"); updateThreadSelection(); openMobilePanel("details");
  await loadThreadPage(false);
}
async function loadThreadPage(nextPage, background = false, stillCurrent = () => true) {
  if (!hasSession() || !state.threadMessageId || state.threadLoading) return;
  if (!background) stopLiveRefresh();
  const epoch = state.sessionEpoch, thread = state.threadEpoch, id = state.threadMessageId;
  const section = element("threadView").closest(".thread-section"), viewport = captureViewport(section), followsLatest = atBottom(section);
  state.threadLoading = true; renderThreadControls();
  let success = false;
  try {
    const result = await request(apiUrl(`${API_PREFIX}/workspaces/${encodeURIComponent(state.selectedWorkspaceId)}/messages/${encodeURIComponent(id)}/thread`, { limit: PAGE_LIMIT, cursor: nextPage ? state.threadCursor : null }), epoch);
    if (!currentThread(epoch, thread) || !stillCurrent()) return;
    mergeUserNames(result);
    state.threadParent = result.parent || null; state.threadParentMissing = result.parent_missing === true;
    const replies = validItems(result.replies?.items), cursor = typeof result.replies?.next_cursor === "string" ? result.replies.next_cursor : null;
    const expanded = state.threadExpanded;
    state.threadReplies = mergeMessages(nextPage || (background && expanded && cursor) ? state.threadReplies : [], replies);
    state.threadExpanded = nextPage || (background && expanded);
    if (!background || !expanded || !cursor || (!state.threadCursor && storedReplyCount(state.threadParent) > state.threadReplies.length)) state.threadCursor = cursor;
    syncThreadParent(state.threadParent); renderThreadView(background); success = true;
    if (nextPage || (background && !followsLatest)) restoreViewport(viewport, section);
    else if (background) restoreViewport(null, section); else section.scrollTop = 0;
  } catch (failure) {
    if (currentThread(epoch, thread) && stillCurrent() && failure !== STALE_REQUEST) {
      if (background) setStatus("liveUpdateStatus", "返信の表示更新に失敗しました。再試行します。", "error");
      else { emptyMessage("threadView", failureText(failure)); if (failure.status === 409) state.threadCursor = null; }
    }
  } finally {
    if (currentThread(epoch, thread)) { state.threadLoading = false; renderThreadControls(); if (!background) scheduleLiveRefresh(); }
  }
  return success;
}
async function loadArchiveStatus() {
  if (!hasSession() || !state.selectedWorkspaceId) return;
  const epoch = state.sessionEpoch, workspace = state.workspaceEpoch, status = ++state.statusEpoch;
  setStatus("statusMessage", "保存状況を取得しています。");
  try {
    const result = await request(`${API_PREFIX}/workspaces/${encodeURIComponent(state.selectedWorkspaceId)}/status`, epoch);
    if (!currentWorkspace(epoch, workspace) || status !== state.statusEpoch) return;
    state.archiveStatus = result;
    element("statusChannels").textContent = formatCount(result.channel_count); element("statusMessages").textContent = formatCount(result.message_count);
    element("statusJobs").textContent = formatCount(result.pending_jobs); element("statusSearch").textContent = result.semantic_ready === true ? "文字列・意味" : "文字列のみ";
    setStatus("statusMessage", "", "ready");
  } catch (failure) {
    if (currentWorkspace(epoch, workspace) && status === state.statusEpoch && failure !== STALE_REQUEST) {
      state.archiveStatus = null; for (const id of ["statusChannels", "statusMessages", "statusJobs", "statusSearch"]) element(id).textContent = "—";
      showFailure("statusMessage", failure);
    }
  }
}

function applyPanelWidths() {
  const open = Boolean(state.threadMessageId || ui.showStatus), nav = element("navigationPane"), detail = element("detailPane");
  detail.classList.toggle("is-desktop-open", open); detail.classList.toggle("is-status-view", ui.showStatus);
  element("detailTitle").textContent = ui.showStatus ? "保存状況" : "スレッド";
  element("openDetails").setAttribute("aria-expanded", String(mobileQuery.matches ? ui.panel === "details" : open));
  element("closeThread").disabled = !mobileQuery.matches && !open;
  if (mobileQuery.matches) { nav.style.width = ""; detail.style.width = ""; return; }
  const sidebarMax = Math.max(200, Math.min(420, innerWidth - 70 - 340 - 8 - (open ? 280 : 0)));
  const sidebarWidth = Math.min(panelWidths.sidebar, sidebarMax), threadMax = Math.max(280, Math.min(620, innerWidth - 70 - sidebarWidth - 340 - 8));
  nav.style.width = `${sidebarWidth}px`; detail.style.width = `${Math.min(panelWidths.thread, threadMax)}px`;
  for (const [id, min, max, width] of [["sidebarResize", 200, sidebarMax, sidebarWidth], ["threadResize", 280, threadMax, Math.min(panelWidths.thread, threadMax)]]) {
    element(id).setAttribute("aria-valuemin", String(min)); element(id).setAttribute("aria-valuemax", String(max)); element(id).setAttribute("aria-valuenow", String(Math.round(width)));
  }
}
function changePanelWidth(panel, value) {
  if (mobileQuery.matches || !Number.isFinite(value)) return;
  const handle = element(panel === "sidebar" ? "sidebarResize" : "threadResize");
  panelWidths[panel] = Math.max(Number(handle.getAttribute("aria-valuemin")), Math.min(Number(handle.getAttribute("aria-valuemax")), value)); applyPanelWidths();
}
function syncPanelAccessibility() {
  for (const [name, id] of [["navigation", "navigationPane"], ["details", "detailPane"]]) {
    const panel = element(id), open = mobileQuery.matches && ui.panel === name;
    panel.classList.toggle("is-open", open); panel.inert = mobileQuery.matches && !open;
    if (mobileQuery.matches && !open) panel.setAttribute("aria-hidden", "true"); else panel.removeAttribute("aria-hidden");
    if (open) { panel.setAttribute("role", "dialog"); panel.setAttribute("aria-modal", "true"); }
    else { panel.removeAttribute("role"); panel.removeAttribute("aria-modal"); }
  }
  const modal = mobileQuery.matches && ui.panel !== null;
  for (const target of document.querySelectorAll(".skip-link, .masthead, .v5-rail, .investigation-pane")) target.inert = modal;
  element("drawerScrim").hidden = !mobileQuery.matches || ui.panel !== "navigation";
  element("openNavigation").setAttribute("aria-expanded", String(mobileQuery.matches && ui.panel === "navigation")); applyPanelWidths();
}
// Mobile history guard. The archive's entries are: the page's first entry (null state), a root guard
// entry above it, and one panel entry per open panel or the account dialog. An edge swipe or the back
// button then closes the panel (popstate) instead of leaving the site. iOS Safari ignores CSS for edge
// swipes, so these history entries are the only control there. Pages outside the archive (login,
// account confirmation) get no entries. Only the browser's tab close, URL change or history list can leave.
const HISTORY_KEY = "slacklogger-view";
const PANEL_NAMES = Object.freeze(["navigation", "details", "account"]);
const ROOT_GUARD_STATE = Object.freeze({ [HISTORY_KEY]: "root" });
const historyPanel = value => value?.[HISTORY_KEY] === "panel" && PANEL_NAMES.includes(value.panel) ? value.panel : null;
const isRootGuard = value => value?.[HISTORY_KEY] === "root";
// The history call that puts a panel entry on top of the current entry; null when it is already there.
function panelEntryPlan(current, name) {
  if (historyPanel(current) === name) return null;
  return { method: historyPanel(current) === null ? "pushState" : "replaceState", state: { [HISTORY_KEY]: "panel", panel: name } };
}
// The history call that puts the root guard on top of the current entry; null when it is already there.
function rootGuardPlan(current) {
  if (isRootGuard(current)) return null;
  return { method: historyPanel(current) === null ? "pushState" : "replaceState", state: ROOT_GUARD_STATE };
}
// Decides what a popstate means: the panel that the reached entry shows, and whether the guard must be re-armed.
// Leaving the root guard re-arms it; a guard-less entry (the page's first entry) is pushed back over.
function traversalPlan(current, guarded) {
  const panel = historyPanel(current);
  return { panel, rearm: guarded && panel === null && !isRootGuard(current) };
}
function applyHistoryPlan(plan) { if (plan) history[plan.method](plan.state, "", location.href); }
function openMobilePanel(name) {
  if (!hasSession() || !mobileQuery.matches) return;
  ui.returnFocus = document.activeElement; ui.panel = name; applyHistoryPlan(panelEntryPlan(history.state, name));
  syncPanelAccessibility(); element(name === "navigation" ? "closeNavigation" : "closeThread").focus();
}
function closeMobilePanel(returnFocus = true) {
  // history.back() removes the entry this panel pushed. Its popstate then finds no open panel.
  if (ui.panel !== null && !leavingPage && historyPanel(history.state) !== null) history.back();
  hideMobilePanel(returnFocus);
}
function hideMobilePanel(returnFocus) {
  const trigger = ui.returnFocus, previousPanel = ui.panel;
  ui.panel = null; ui.returnFocus = null; syncPanelAccessibility();
  if (!returnFocus || !previousPanel || !hasSession()) return;
  if (trigger instanceof HTMLElement && trigger.isConnected && trigger.getClientRects().length && !trigger.closest("[inert]")) trigger.focus();
  else element(mobileQuery.matches ? (previousPanel === "navigation" ? "openNavigation" : "openDetails") : "mainTitle").focus();
}
function closeThread() {
  const trigger = ui.threadTrigger; closeMobilePanel(); resetThreadView();
  if (!mobileQuery.matches && hasSession()) {
    if (trigger instanceof HTMLElement && trigger.isConnected) trigger.focus(); else element("mainTitle").focus();
  }
}
function openSessionSettings() {
  if (!hasSession()) return;
  closeMobilePanel(false);
  const dialog = element("sessionDialog");
  if (dialog.open) return;
  if (guardActive()) applyHistoryPlan(panelEntryPlan(history.state, "account"));
  dialog.showModal();
}
// Back gesture or back button: the entry decides which panel stays open. Leaving the root re-arms the guard.
function onHistoryTraversal() {
  // Back closes an open preview and keeps the panel under it.
  if (element("previewDialog").open) {
    closePreview();
    if (guardActive() && hasSession()) applyHistoryPlan(ui.panel ? panelEntryPlan(history.state, ui.panel) : rootGuardPlan(history.state));
    return;
  }
  const plan = traversalPlan(history.state, guardActive() && hasSession());
  const drawer = plan.panel === "account" ? null : plan.panel;
  if (ui.panel !== drawer) {
    if (ui.panel !== null) hideMobilePanel(true);
    if (drawer && mobileQuery.matches && hasSession()) { ui.panel = drawer; syncPanelAccessibility(); }
  }
  if (guardActive() && plan.panel !== "account" && element("sessionDialog").open) element("sessionDialog").close();
  if (plan.rearm) applyHistoryPlan(rootGuardPlan(history.state));
}
function onGlobalKeyDown(event) {
  // The preview is a modal dialog: the browser handles Escape and focus.
  if (event.isComposing || !hasSession() || element("previewDialog").open) return;
  if ((event.metaKey || event.ctrlKey) && event.key.toLowerCase() === "k") { event.preventDefault(); element("channelOnly").checked = false; showSearch(); element("searchQuery").select(); return; }
  if (event.key === "Escape") {
    if (element("sessionDialog").open) return;
    if (ui.panel) { event.preventDefault(); closeMobilePanel(); }
    else if (state.threadMessageId || ui.showStatus) { event.preventDefault(); closeThread(); } return;
  }
  if (event.key !== "Tab" || !mobileQuery.matches || !ui.panel) return;
  const panel = element(ui.panel === "navigation" ? "navigationPane" : "detailPane");
  const focusable = [...panel.querySelectorAll("button:not(:disabled), input:not(:disabled), select:not(:disabled), summary, [tabindex]:not([tabindex='-1'])")].filter(target => target.getClientRects().length && !target.closest("[inert]"));
  const first = focusable[0], last = focusable[focusable.length - 1];
  if (event.shiftKey && (document.activeElement === first || !panel.contains(document.activeElement))) { event.preventDefault(); last?.focus(); }
  else if (!event.shiftKey && (document.activeElement === last || !panel.contains(document.activeElement))) { event.preventDefault(); first?.focus(); }
}

element("loginForm").addEventListener("submit", event => {
  if (!auth.loginReady || auth.checking || auth.logoutPending || auth.logoutUncertain) { event.preventDefault(); return; }
  // Native navigation follows the server's Slack redirect. No named controls,
  // hidden inputs, JS fetch, redirect parameters, or form body values are used.
  element("loginButton").disabled = true; setStatus("welcomeStatus", "Slackのログイン画面へ移動しています。");
});
element("retrySession").addEventListener("click", () => void checkSession());
element("retryLogout").addEventListener("click", () => void logout());
element("clearToken").addEventListener("click", () => void logout());
element("confirmAccount").addEventListener("click", confirmAccount);
for (const id of ["switchAccountConfirmation", "switchAccountSession"]) element(id).addEventListener("click", () => { if (accountReady()) void logout(true); });
element("moreChannels").addEventListener("click", () => void loadChannels(true));
element("retryChannels").addEventListener("click", () => void loadChannels(false));
element("moreResults").addEventListener("click", () => void (state.resultKind === "search" ? runSearchPage(true) : loadTimeline(true)));
element("recentResults").addEventListener("click", () => void loadRecent(state.recentOpen));
element("moreReplies").addEventListener("click", () => void loadThreadPage(true));
element("refreshThread").addEventListener("click", () => void loadThreadPage(false));
element("refreshResults").addEventListener("click", () => void refreshResults());
element("refreshStatus").addEventListener("click", () => void loadArchiveStatus());
element("searchForm").addEventListener("submit", event => void submitSearch(event));
element("backToTimeline").addEventListener("click", () => { if (state.selectedChannelId) { selectChannel(state.selectedChannelId); element("mainTitle").focus(); } });
element("openNavigation").addEventListener("click", () => openMobilePanel("navigation"));
element("closeNavigation").addEventListener("click", () => closeMobilePanel());
element("drawerScrim").addEventListener("click", () => closeMobilePanel());
element("openDetails").addEventListener("click", () => { ui.showStatus = true; applyPanelWidths(); openMobilePanel("details"); });
element("closeThread").addEventListener("click", closeThread);
for (const id of ["globalSearch", "searchOpen", "railSearch"]) element(id).addEventListener("click", () => { element("channelOnly").checked = id === "searchOpen" && Boolean(state.selectedChannelId); showSearch(); });
element("filtersOpen").addEventListener("click", () => showSearch(true));
element("searchClose").addEventListener("click", () => { element("searchForm").hidden = true; element("searchQuery").value = ""; if (state.resultKind === "search" && state.selectedChannelId) selectChannel(state.selectedChannelId); element("searchOpen").focus(); });
element("messagesTab").addEventListener("click", () => setContentTab("messages"));
element("filesTab").addEventListener("click", () => setContentTab("files"));
element("railFiles").addEventListener("click", () => { closeMobilePanel(false); setContentTab("files"); });
element("railMentions").addEventListener("click", openMentions);
element("mentionNavigation").addEventListener("click", () => openMobilePanel("navigation"));
element("mentionReload").addEventListener("click", () => void loadMentions());
element("mentionBack").addEventListener("click", () => {
  const user = ui.mentions.user; ui.mentions.user = null;
  void loadMentions().then(() => (element("mentionBody").querySelector(`[data-user-id="${CSS.escape(user || "")}"]`) || element("mentionTitle")).focus());
});
element("mentionRange").addEventListener("click", event => {
  const button = event.target.closest("button[data-range]"); if (!button) return;
  setMentionRange(button.dataset.range);
  // A chosen period is shown at once only when both of its dates are already there.
  if (button.dataset.range !== "custom" || mentionDays("custom", element("mentionFrom").value, element("mentionTo").value, Date.now())) void loadMentions();
  else element("mentionFrom").focus();
});
element("mentionForm").addEventListener("submit", event => { event.preventDefault(); void loadMentions(); });
element("homeView").addEventListener("click", () => { if (leaveMentions()) return; if (state.resultKind === "search" && state.selectedChannelId) selectChannel(state.selectedChannelId); setContentTab("messages"); });
element("workspaceRail").addEventListener("click", () => { if (mobileQuery.matches) openMobilePanel("navigation"); else { element("workspacePicker").open = !element("workspacePicker").open; element("workspacePicker").querySelector("summary").focus(); } });
for (const id of ["sessionToggle", "connectionBadge"]) element(id).addEventListener("click", openSessionSettings);
element("sessionClose").addEventListener("click", () => element("sessionDialog").close());
element("previewClose").addEventListener("click", closePreview);
element("previewDialog").addEventListener("close", () => { if (!element("previewDialog").open) closePreview(); });
// The account dialog pushed an entry when it opened; closing it by any button or Escape pops that entry.
element("sessionDialog").addEventListener("close", () => { if (!leavingPage && historyPanel(history.state) === "account") history.back(); });
window.addEventListener("popstate", onHistoryTraversal);
element("messageList").addEventListener("scroll", updateJumpLatest, { passive: true });
element("jumpLatest").addEventListener("click", () => element("messageList").scrollTo({ top: element("messageList").scrollHeight, behavior: window.matchMedia("(prefers-reduced-motion: reduce)").matches ? "auto" : "smooth" }));
element("messagesTab").parentElement.addEventListener("keydown", event => {
  if (!["ArrowLeft", "ArrowRight", "Home", "End"].includes(event.key)) return;
  event.preventDefault(); const id = event.key === "Home" ? "messagesTab" : event.key === "End" ? "filesTab" : ui.contentTab === "files" ? "messagesTab" : "filesTab"; element(id).click(); element(id).focus();
});
for (const panel of ["sidebar", "thread"]) {
  const handle = element(panel === "sidebar" ? "sidebarResize" : "threadResize");
  handle.addEventListener("pointerdown", event => {
    if (mobileQuery.matches || event.button !== 0) return;
    event.preventDefault(); handle.setPointerCapture(event.pointerId); handle.classList.add("dragging"); document.body.classList.add("resizing");
    const move = e => changePanelWidth(panel, panel === "sidebar" ? e.clientX - 70 : innerWidth - e.clientX - 6);
    const end = () => { handle.removeEventListener("pointermove", move); for (const type of ["pointerup", "pointercancel", "lostpointercapture"]) handle.removeEventListener(type, end); handle.classList.remove("dragging"); document.body.classList.remove("resizing"); };
    handle.addEventListener("pointermove", move); for (const type of ["pointerup", "pointercancel", "lostpointercapture"]) handle.addEventListener(type, end);
  });
  handle.addEventListener("keydown", event => {
    if (["ArrowLeft", "ArrowRight"].includes(event.key)) { event.preventDefault(); changePanelWidth(panel, Number(handle.getAttribute("aria-valuenow")) + (event.key === "ArrowRight" ? 1 : -1) * (panel === "sidebar" ? 1 : -1) * (event.shiftKey ? 40 : 16)); }
    if (event.key === "Home") { event.preventDefault(); changePanelWidth(panel, panel === "sidebar" ? 260 : 385); }
  });
  handle.addEventListener("dblclick", () => changePanelWidth(panel, panel === "sidebar" ? 260 : 385));
}
document.addEventListener("keydown", onGlobalKeyDown);
mobileQuery.addEventListener("change", () => {
  closeMobilePanel(false); applyPanelWidths();
  const active = document.activeElement;
  if (hasSession() && active instanceof HTMLElement && (active.closest("[inert]") || !active.getClientRects().length)) element("mainTitle").focus({ preventScroll: true });
});
window.addEventListener("resize", () => { applyPanelWidths(); updateJumpLatest(); });
document.addEventListener("visibilitychange", onVisibilityChanged);
window.addEventListener("offline", () => { stopLiveRefresh(); if (hasSession()) setStatus("liveUpdateStatus", "オフラインのため表示更新は待機中です。", "warning"); });
window.addEventListener("online", () => {
  if (document.visibilityState !== "visible") return;
  if (auth.suspended) void checkSession(true); else scheduleLiveRefresh(0);
});
window.addEventListener("pagehide", () => {
  leavingPage = true;
  if (auth.logoutPending) { auth.logoutPending = false; auth.logoutUncertain = true; }
  resetSessionView(); showWelcome("ログイン状態を確認してください。", undefined, true);
});
window.addEventListener("pageshow", event => {
  leavingPage = false;
  if (!event.persisted) return;
  // pagehide cleared the BFCache snapshot, and a fresh /me gates re-entry.
  if (auth.logoutUncertain) showWelcome("ログアウトの完了を確認できません。再試行してください。", "error");
  else void checkSession();
});
syncPanelAccessibility();
void checkSession();
