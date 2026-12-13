// What the Tauri desktop bridge (tauriBridge.ts) exposes as `window.crossagents`. The
// desktop backend does all hub I/O; the token never reaches the page.

export type HubResponse = { status: number; body: string };

/** A development build of the hub running where the GUI's own would (src-tauri/src/startup.rs). */
export type DevHub = { exe: string; running: string; shipped: string };

/** Where the GUI's own update stands (src-tauri/src/updates.rs). Times are ISO strings. */
export type UpdateState =
  | { state: "manual"; current: string; reason: string }
  | { state: "idle"; current: string }
  | { state: "checking"; current: string }
  | { state: "latest"; current: string; checked_at: string }
  | { state: "downloading"; current: string; version: string; percent: number }
  | { state: "ready"; current: string; version: string }
  | { state: "error"; current: string; message: string; checked_at: string };

/**
 * A hub on another machine, reached over SSH (docs/MULTI-NODE.md §4.3). `host` may be an alias
 * of `~/.ssh/config`; `command` is the `crossagents` to run there when it is not found by itself.
 */
export type RemoteTarget = { host: string; user?: string; sshPort?: number; command?: string };
/** Tunnel to the remote hub. `stopped`: it no longer retries (revoked, or re-pair needed). */
export type TunnelState = {
  status: "connecting" | "connected" | "offline";
  localPort?: number;
  remotePort?: number;
  reason?: string;
  stopped?: boolean;
  /** Actual transport, independent of the configured preference. */
  path?: "direct" | "public" | "relay" | "ssh";
  rttMs?: number;
};
export type RouteSettings = { mode: "ssh" } | { mode: "link"; publicAddr?: string; relay?: string };
/** How the remote hub is reached: an SSH tunnel, or the built-in hole punching (a pairing code). */
export type Via = "ssh" | "link";
/** Local mode (this machine's hub) or remote mode (a paired hub elsewhere). Never carries the token. */
export type ConnectionState = {
  mode: "local" | "remote";
  /** Packaged: the hub executable is present; development: true. */
  bundledHub: boolean;
  remote?: {
    target: RemoteTarget; via: Via; deviceName: string; deviceId: string; pairedAt: string;
    sshOrigin?: boolean;
    link?: { public_addr?: string; relay?: string; custom_relay?: boolean };
  };
  tunnel?: TunnelState;
  defaultDeviceName: string;
  /** In remote mode, also register this machine as an execution node so its local CLIs are usable. */
  shareNode?: boolean;
  /** Local execution node status in remote mode ("connecting" | "connected" | "disabled" | "offline" | "unsupported" | "missing" | ...). */
  nodeStatus?: string;
};
/** Pairing goes: find the hub there, `device add`, start the tunnel, check the token. */
export type PairStep = "locate" | "pair" | "tunnel" | "check" | "redeem" | "forward";

/** A machine on this person's Tailscale network, as `tailscale status --json` shows it (src-tauri/src/remote.rs). */
export type TailscaleOs = "windows" | "macos" | "linux" | "ios" | "android" | "other";
export type TailscalePeer = {
  hostName: string;
  /** The MagicDNS name, without the trailing dot. */
  dnsName?: string;
  ips: string[];
  os: TailscaleOs;
  online: boolean;
  /** ISO time; absent while the peer is online (Tailscale reports the zero time then). */
  lastSeen?: string;
};
/**
 * This machine's Tailscale. `missing`: no `tailscale` command found (PATH, or the app's usual place);
 * `stopped`: the command could not report a state (`error` says why); `needs-login`; `running`.
 */
export type TailscaleStatus = {
  state: "missing" | "stopped" | "needs-login" | "running";
  error?: string;
  self?: TailscalePeer;
  peers: TailscalePeer[];
};

/** A console entry a browser tab logged (src-tauri/src/browser_console.js). */
export type BrowserConsoleEntry = { level: string; text: string; ts: number };

export type BookmarkLink = { kind: "url"; id: string; name: string; url: string };
export type BookmarkFolder = { kind: "folder"; id: string; name: string; children: BookmarkLink[] };
export type BookmarkEntry = BookmarkLink | BookmarkFolder;

export type ChromeTabInfo = {
  tab: string;
  rawId: number;
  url: string;
  title: string;
  active: boolean;
};

export type ChromeBridgeStatus = {
  connected: boolean;
  port: number;
  extensionDir: string;
  version?: string | null;
  expectedVersion?: string;
  tabs: ChromeTabInfo[];
};

export type BrowserNetworkEntry = {
  kind: string;
  method: string;
  url: string;
  status?: number;
  ok?: boolean;
  mime?: string;
  duration_ms: number;
  transfer_bytes?: number;
  error?: string;
  ts: number;
};

export type BrowserNetworkResult = {
  url: string;
  total: number;
  entries: BrowserNetworkEntry[];
};

export type BrowserEvalResult = {
  ok: true;
  value_type: string;
  output: string;
};

export type BrowserCookieMeta = {
  name: string;
  domain?: string;
  path?: string;
  http_only: boolean;
  secure?: boolean;
  same_site?: string;
  expires?: number | null;
  value_len: number;
};

export type BrowserCookieValue = {
  name: string;
  value: string;
  domain?: string;
  path?: string;
  http_only: boolean;
  secure?: boolean;
  same_site?: string;
  expires?: number | null;
};

export type BrowserStorageResult = {
  url: string;
  origin: string;
  scope?: string;
  local_storage: Array<{ key: string; value_len: number; value?: string }>;
  session_storage: Array<{ key: string; value_len: number; value?: string }>;
  cookies?: BrowserCookieMeta[];
  missing_keys?: string[];
};

export type BrowserCookiesQuery = {
  id?: number;
  domain?: string;
  names?: string[];
  includeValues: boolean;
};

export type BrowserCookiesResult = {
  source: "builtin" | "chrome";
  domain: string;
  cookies: Array<BrowserCookieMeta | BrowserCookieValue>;
  missing?: string[];
};

export type BrowserScrollResult = {
  ok: true;
  scroll_y?: number;
  max_scroll_y?: number;
  at_top?: boolean;
  at_bottom?: boolean;
};

export type BrowserProbeResult = {
  matched: boolean;
  url: string;
  title: string;
  readyState?: string;
};

/**
 * The built-in browser's tabs (run note browser/contract §3), as `window.crossagents.browser`
 * exposes them (tauriBridge.ts). Every call names the tab by its numeric id.
 */
export type BrowserBridge = {
  /** The page's interactive elements carrying `[ref=N]`, text content, url and title. */
  snapshot(wcId: number, opts?: { selector?: string; maxChars?: number }): Promise<{ text: string; url: string; title: string }>;
  click(wcId: number, ref: number): Promise<{ ok: true }>;
  type(wcId: number, ref: number, text: string, submit?: boolean, clear?: boolean): Promise<{ ok: true }>;
  select(wcId: number, ref: number, value: string): Promise<{ ok: true; selected_value: string; selected_label: string }>;
  press(wcId: number, key: string): Promise<{ ok: true }>;
  scroll(wcId: number, dy: number, ref?: number): Promise<BrowserScrollResult>;
  probe(wcId: number, cond: { text?: string; textGone?: string; selector?: string; url?: string }): Promise<BrowserProbeResult>;
  screenshot(wcId: number): Promise<{ base64: string; mime: "image/png" }>;
  console(wcId: number): Promise<BrowserConsoleEntry[]>;
  network(wcId: number, opts?: { filter?: string; limit?: number }): Promise<BrowserNetworkResult>;
  eval(wcId: number, expression: string): Promise<BrowserEvalResult>;
  storage(wcId: number, opts?: { includeValues?: boolean; scope?: string; keys?: string[] }): Promise<BrowserStorageResult>;
  cookies(query: BrowserCookiesQuery): Promise<BrowserCookiesResult>;
  /** A local file's preview url; the desktop shell lets the tab read that file's folder. */
  fileUrl(absPath: string): Promise<string>;
  scopedFileUrl?(scope: string, path: string): Promise<string>;
  importSession?(id: number, file: string, key: string): Promise<{ count: number }>;
  /** The url of a new tab the page asked for (a `window.open` or `target=_blank` in a tab). */
  onOpenTab(listener: (url: string) => void): () => void;
  /** Reads the person's local Chrome / Edge bookmark bar. */
  bookmarks?(): Promise<{ source: string | null; entries: BookmarkEntry[] }>;
  /** Opens an http(s) URL in the person's external browser (Chrome). */
  openExternal?(url: string): Promise<{ ok: true }>;
  /** Status and open tabs of the companion Chrome extension bridge. */
  chromeStatus?(): Promise<ChromeBridgeStatus>;
  /** Runs a `browser_*` tool against a `chrome:<id>` tab in the person's real Chrome. */
  chromeAction?(payload: Record<string, unknown>): Promise<unknown>;
  /** Brings a `chrome:<id>` tab to the front in the person's real Chrome. */
  chromeActivate?(tab: string): Promise<{ ok: true }>;
  /** Pulls decrypted cookies from the person's running Chrome into `persist:browser`. */
  chromeSyncCookies?(opts?: { tab?: string; urls?: string[] }): Promise<{ count: number }>;
  /** Opens the unpacked Chrome extension directory in the system file manager. */
  openExtensionFolder?(): Promise<{ dir: string }>;
};

export type NativeBrowserEvent = { kind: "started" | "finished"; url: string }
  | { kind: "title"; title: string }
  | { kind: "open"; url: string };

export type NativeBrowser = {
  create(id: number, url: string, onEvent: (event: NativeBrowserEvent) => void): Promise<void>;
  bounds(id: number, bounds: { x: number; y: number; width: number; height: number } | null): Promise<void>;
  navigate(id: number, url: string): Promise<void>;
  step(id: number, action: "back" | "forward" | "reload" | "stop"): Promise<void>;
  style(id: number, css: string): Promise<void>;
  close(id: number): Promise<void>;
};

export type WindowMode = "efficiency" | "classic" | "mini";
export type DockEdge = "none" | "left" | "right" | "top";

export type WindowModeSnapshot = {
  mode: WindowMode;
  alwaysOnTop: boolean;
  opacity: number;
  miniCollapsed: boolean;
  edgeDock: boolean;
  dockedEdge: DockEdge;
  dockHidden: boolean;
};

export interface CrossAgentsBridge {
  /** The built-in browser (native child webviews); absent where the page has no tab of its own. */
  browser?: BrowserBridge;
  nativeBrowser?: NativeBrowser;
  /**
   * Which hub the GUI talks to (src-tauri/src/remote.rs). Switching mode, pairing anew or
   * forgetting while remote reloads the window. Desktop only.
   */
  connection?: {
    get(): Promise<ConnectionState>;
    /** Rejects with the reason (ssh's stderr as it is) when pairing fails. */
    pair(target: RemoteTarget, deviceName: string): Promise<ConnectionState>;
    /** Pairs by a one-time code made on the hub's machine (hole punching). */
    pairCode(code: string, deviceName: string): Promise<ConnectionState>;
    use(mode: "local" | "remote"): Promise<ConnectionState>;
    setShareNode?(enabled: boolean): Promise<ConnectionState>;
    setRoute?(deviceId: string, settings: RouteSettings): Promise<ConnectionState>;
    reconnect(): Promise<ConnectionState>;
    /** Forgets the pairing here only; the device stays on the hub until revoked there. */
    forget(): Promise<ConnectionState>;
    importPairing?(file: string, key: string): Promise<ConnectionState>;
    onState(listener: (state: ConnectionState) => void): () => void;
    onPairStep(listener: (step: PairStep) => void): () => void;
  };
  /** Desktop recovery state and durable extension startup reporting (desktop only). */
  extensions?: {
    /** Origin for installed extension assets when the desktop shell uses a shared protocol host. */
    assetBase?: string;
    safeMode(): Promise<{ enabled: boolean; reason: string | null }>;
    /** Await before importing/activating any extension, so a crash is remembered. */
    loading(): Promise<void>;
    /** Report once startup extension loading has settled, including handled failures. */
    ready(): Promise<void>;
  };
  /** Forwards one API request to the hub. Rejects when the hub cannot be reached. */
  request(method: string, path: string, body: string | null): Promise<HubResponse>;
  /** (Re)starts relaying `GET /v1/events`: live events, resuming by id after a drop. */
  startEvents(): void;
  /** Raw `data` of each SSE message. Returns an unsubscribe function. */
  onEvent(listener: (data: string) => void): () => void;
  /** "connecting", "connected" or "offline: <reason>". Returns an unsubscribe function. */
  onStatus(listener: (status: string) => void): () => void;
  /**
   * (Re)starts relaying a terminal's output (`GET /v1/terminals/{id}/output`) as `connection`,
   * reconnecting after a drop. A plain browser page has no relay, and so no terminals.
   */
  terminalStart?(id: string, connection: string): void;
  terminalStop?(id: string): void;
  /**
   * Each frame's raw `data` (`TerminalFrame`), and the relay's own `{"type":"reconnecting"}`
   * and `{"type":"gone"}`. Returns an unsubscribe function.
   */
  onTerminal?(listener: (id: string, data: string) => void): () => void;
  /** The development hub running instead of the shipped one; null when it is ours (or remote). Packaged GUI only. */
  devHub?(): Promise<DevHub | null>;
  /** Stops the development hub and starts the shipped one. Rejects with the reason it could not (e.g. remote mode). */
  useShippedHub?(): Promise<void>;
  /** Asks for a folder in the system dialog; null when cancelled. Rejects in remote mode (the folder is on the hub's machine). */
  pickFolder?(): Promise<string | null>;
  writeClipboard?(text: string): Promise<void>;
  /**
   * Opens a file of a scope (`scope` is its API prefix, e.g. `/v1/agents/Rex`; `path` is relative
   * to its root) with the system's default program. The main process first asks the hub's
   * `files/resolve` that the path is inside the workspace; rejects with the reason when not.
   */
  openPath?(scope: string, path: string): Promise<{ copy: boolean }>;
  /** The page's theme changed: the window frame follows it. */
  setTheme?(theme: { dark: boolean; background: string; foreground: string }): void;
  /**
   * A system notice (a toast). The main process drops it while the window is in front: with
   * the window focused the page already shows what happened.
   */
  notify?(notice: { title: string; body: string; agentId?: string }): void;
  /** The person clicked a notice: open that conversation. Returns an unsubscribe function. */
  onNoticeOpen?(listener: (agentId: string) => void): () => void;
  /** The GUI's update, and checking or installing it. `null`: this build does not update itself. */
  updates?: {
    get(): Promise<UpdateState | null>;
    check(): Promise<UpdateState | null>;
    install(): void;
    onState(listener: (state: UpdateState) => void): () => void;
  };
  /** A window command from the page's menu (src-tauri/src/desktop.rs `window_command`). */
  command?(name: "drag" | "minimize" | "maximize" | "close" | "zoomIn" | "zoomOut" | "zoomReset" | "reload" | "devtools" | "fullscreen" | "quit"): void;
  /** QQ-style three-mode desktop window controls (efficiency / classic / mini). */
  windowMode?: {
    get(): Promise<WindowModeSnapshot>;
    set(mode: WindowMode): Promise<WindowModeSnapshot>;
    setAlwaysOnTop(enabled: boolean): Promise<WindowModeSnapshot>;
    setOpacity(opacity: number, persist?: boolean): Promise<WindowModeSnapshot>;
    setMiniCollapsed(collapsed: boolean): Promise<WindowModeSnapshot>;
    setEdgeDock(enabled: boolean): Promise<WindowModeSnapshot>;
    setDockHold(held: boolean): Promise<void>;
    dockNow(edge?: DockEdge): Promise<WindowModeSnapshot>;
    onChange(listener: (state: WindowModeSnapshot) => void): () => void;
  };
  /** This machine's Tailscale state and peers (src-tauri/src/remote.rs). Desktop only. */
  tailscale?: { status(): Promise<TailscaleStatus> };
}

declare global {
  interface Window {
    crossagents?: CrossAgentsBridge;
  }
}
