/** Shared IPC payload types (mirrors the Rust structs in src-tauri). */

/** Which cloud drive an entry belongs to. */
export type ProviderId = "quark" | "yun139" | "aliyun" | "pan123" | "baidu" | "pan115" | "cloud189";

export const PROVIDERS: {
  id: ProviderId;
  name: string;
  short: string;
  /** Bundled logo under `public/`. */
  logo: string;
}[] = [
  { id: "quark", name: "夸克网盘", short: "夸克", logo: "/netdisk-quark.png" },
  { id: "yun139", name: "中国移动云盘", short: "移动", logo: "/netdisk-yun139.png" },
  { id: "aliyun", name: "阿里云盘", short: "阿里", logo: "/netdisk-aliyun.png" },
  { id: "pan123", name: "123 云盘", short: "123", logo: "/netdisk-pan123.png" },
  { id: "pan115", name: "115 网盘", short: "115", logo: "/netdisk-115.png" },
  { id: "baidu", name: "百度网盘", short: "百度", logo: "/netdisk-baidu.png" },
  { id: "cloud189", name: "天翼云盘", short: "天翼", logo: "/netdisk-cloud189.png" },
];

export interface EntryDto {
  /** Qualified id: `"<provider>:<native>"`. */
  fid: string;
  name: string;
  pdirFid: string;
  size: number;
  isDir: boolean;
  formatType: string;
  updatedAt: number;
  createdAt: number;
  ext: string;
  provider: ProviderId;
  /**
   * Pre-signed preview url from the drive's own listing. It expires within
   * hours and the CSP blocks remote hosts, so it is only ever handed to
   * `api.inlineImage` — never bound to an `<img src>` directly.
   */
  thumb?: string | null;
}

export interface ProviderCapabilities {
  shareOpen: boolean;
  shareCreate: boolean;
  move: boolean;
  copy: boolean;
  search: boolean;
  rename: boolean;
  folders: boolean;
  /** Has a recycle bin we can list and restore from. */
  recycle: boolean;
}

/** One row of a drive's recycle bin (`recycle_list`). */
export interface RecycleEntry {
  /** Qualified id: `"<provider>:<native>"`. */
  fid: string;
  name: string;
  isDir: boolean;
  size: number;
  /** Unix ms of the deletion, when the drive reports it. */
  deletedAt: number;
  /** Drive-specific handle (Quark's recycle `record_id`). */
  token: string;
  provider: ProviderId;
}

export interface ProviderAuthState {
  provider: ProviderId;
  authenticated: boolean;
  source: string;
  masked: string | null;
  credentialPath: string;
  nickname: string | null;
  /** Inlined `data:` URL; the CSP blocks remote avatar hosts. */
  avatar?: string | null;
  capabilities: ProviderCapabilities;
}

export interface QuotaInfo {
  used: number;
  total: number;
}

/**
 * Monthly download allowance, for drives that meter downloads separately from
 * storage (123 云盘 free accounts). `left` is what is still available.
 */
export interface TrafficInfo {
  left: number;
  share: number;
  direct: number;
}

/** Nickname + avatar of one signed-in drive, from `provider_profiles`. */
export interface ProfileInfo {
  provider: ProviderId;
  nickname: string | null;
  /** Inlined `data:` URL. */
  avatar: string | null;
}
export interface PathNode {
  fid: string;
  name: string;
}

export interface DirListing {
  pdirFid: string;
  entries: EntryDto[];
  total: number;
}

export interface SearchHit {
  entry: EntryDto;
  path: PathNode[];
}

export interface AuthStatus {
  authenticated: boolean;
  source: "env" | "file" | "none" | string;
  masked: string | null;
  cookiePath: string;
}

export interface TransferTask {
  id: string;
  /**
   * `copy`/`move` are cross-drive jobs: stream down, then upload.
   *
   * `folder` is a whole folder as one row: the backend walks it and downloads
   * the files as hidden children, so the list does not explode into thousands
   * of rows.
   */
  kind: "download" | "upload" | "copy" | "move" | "folder";
  name: string;
  fid: string | null;
  localPath: string;
  remoteDirFid: string | null;
  size: number;
  transferred: number;
  /**
   * Bytes the drive has read while preparing the upload (hashing, slice list,
   * precreate). Non-zero only while `status === "hashing"`; the upload itself
   * reports through `transferred`.
   */
  prepared?: number;
  /**
   * How many connections the segmented downloader had open, and how the file
   * was cut up. Zero for single-stream downloads and for uploads. Without this
   * the list cannot tell a 256-connection transfer from one slow stream, which
   * is the first thing anyone asks when a download looks stuck.
   */
  connections?: number;
  segments?: number;
  segmentsDone?: number;
  speed: number;
  status:
    | "queued"
    | "hashing"
    | "running"
    | "paused"
    | "done"
    | "failed"
    | "canceled";
  error: string | null;
  /** Times the queue restarted this job by itself after a hiccup. */
  attempts?: number;
  /** Epoch ms; while `queued`, the moment the automatic retry fires. */
  retryAt?: number | null;
  /** Pinned jobs sort above their peers and start before them. */
  pinned?: boolean;
  /** Per-task cap in KiB/s; absent follows the global setting. */
  limitKbps?: number | null;
  createdAt: number;
  updatedAt: number;
  rapid: boolean;
  /** Partial file a failed download can resume from. */
  partPath?: string | null;
  /** Present for share downloads, so a retry can rebuild the request. */
  share?: { fidToken: string; pwdId: string; stoken: string } | null;
  /** Which drive this task belongs to, for the badge in the list. */
  provider?: ProviderId | "";
  /** Hidden children of a folder task point back at it. */
  parent?: string | null;
  /** Bookkeeping row the list must not show (a file inside a folder task). */
  hidden?: boolean;
  /** A folder task is still walking the remote tree. */
  listing?: boolean;
  /** How many files a folder task has found / finished / failed. */
  childrenTotal?: number;
  childrenDone?: number;
  childrenFailed?: number;
  /**
   * Present when a whole local folder is uploaded as one row: its hidden
   * children are the individual file uploads.
   */
  uploadDir?: {
    provider: ProviderId | "";
    pdirFid: string;
    path: string;
    name: string;
    conflict: string;
  } | null;
  /** Present for cross-drive moves/copies; `files` shrinks as they land. */
  cross?: {
    fromProvider: ProviderId | "";
    toProvider: ProviderId | "";
    toPdirFid: string;
    copy: boolean;
    files: { fid: string; name: string; size: number; toParent: string }[];
  } | null;
}

/**
 * What one drive may use at once. Every field is optional: leaving one out
 * follows the app-wide setting, which is why the drive list can stay short.
 */
export interface DriveLimits {
  /** Simultaneous downloads for this drive (1..16). */
  downloadJobs?: number | null;
  /** Simultaneous uploads for this drive. */
  uploadJobs?: number | null;
  /** Download cap in KiB/s; 0 means unlimited for this drive. */
  downloadCapKbps?: number | null;
  /** Upload cap in KiB/s; 0 means unlimited for this drive. */
  uploadCapKbps?: number | null;
}

export interface Settings {
  downloadDir: string;
  uploadConflict: string;
  /** Simultaneous downloads. */
  concurrentTransfers: number;
  /** Simultaneous uploads, counted apart from downloads. */
  concurrentUploads: number;
  /** Download speed cap in KiB/s; 0 means unlimited. */
  speedLimitKbps: number;
  /** Upload speed cap in KiB/s; 0 means unlimited. */
  speedLimitUploadKbps: number;
  /** Per-drive overrides, keyed by provider id. */
  driveLimits: Partial<Record<ProviderId, DriveLimits>>;
  confirmDelete: boolean;
  apiBaseUrl: string;
  showHidden: boolean;
  listDensity: string;
  lastDirFid: string;
  /** Keep running in the tray after the window is closed. */
  closeToTray: boolean;
  /** Desktop notifications for transfers and share links. */
  notifications: boolean;
  /** Transfers list layout: `card` or `compact`. */
  transferDensity: string;
  /** `system`, `inapp` or `silent`. */
  notifyMode: string;
}

export interface AppInfo {
  version: string;
  configDir: string;
  cookiePath: string;
  downloadDir: string;
  platform: string;
  /** Log file the app appends to; shown so a user can attach it to a bug report. */
  logPath: string | null;
}

export interface AccountInfo {
  nickname: string;
  /** Inlined `data:` URL — remote avatar hosts are outside the CSP. */
  avatar: string | null;
}

export interface ShareEntry {
  fid: string;
  token: string;
  name: string;
  size: number;
  isDir: boolean;
  updatedAt: number;
}

export interface ShareSession {
  /** `quark` / `yun139` / `aliyun` / `pan123` / `baidu`. */
  provider: ProviderId;
  pwdId: string;
  passcode: string;
  stoken: string;
  title: string;
  owner: string;
  ownerAvatar: string | null;
  fileNum: number;
  totalSize: number;
  expiredAt: number;
  firstFid: string | null;
  /** Whether this drive can save share entries into the user's own drive. */
  canSave: boolean;
  /** Browser address of the share, for "open in browser". */
  webUrl: string | null;
}

export interface ShareListing {
  pdirFid: string;
  entries: ShareEntry[];
  total: number;
}

/** The result of creating a share out of one's own files. */
export interface ShareCreated {
  url: string;
  /** Empty when the drive allows a link without a code. */
  passcode: string;
  /** ms since the epoch; 0 when permanent or unknown. */
  expiredAt: number;
  shareId: string;
}

/** A share the user already created, as listed by the drive. */
export interface ShareRecord {
  /** Drive-side id; pass it back to `shareRevoke`. */
  shareId: string;
  /** Browser address; empty when the drive does not echo it back. */
  url: string;
  title: string;
  /** Empty for a code-free share — 百度 never echoes the code. */
  passcode: string;
  /** ms since the epoch; 0 when permanent or unknown. */
  expiredAt: number;
  createdAt: number;
  fileNum: number;
  size: number;
  visitCount: number;
  saveCount: number;
  downloadCount: number;
  expired: boolean;
  /** Qualified ids the share covers, when the drive reports them. */
  fids: string[];
}

/** One line of the in-app console (backend `ylog!` or a frontend event). */
export interface LogEntry {
  seq: number;
  /** `HH:MM:SS.mmm`, local time. */
  at: string;
  /** `log` | `ok` | `warn` | `error` | `invoke`. */
  level: string;
  /** Module name, `console`, or the Tauri command that was called. */
  target: string;
  message: string;
}

/** One recorded HTTP request (backend `net.rs`), for the network panel. */
export interface NetRecord {
  seq: number;
  /** `HH:MM:SS.mmm`, local time. */
  at: string;
  /** Who made the call: `cloud189`, `quark`, `download`, … */
  tag: string;
  method: string;
  /** Redacted: secret query values are already masked. */
  url: string;
  status: number | null;
  /** Milliseconds from send to the last byte this recording waited for. */
  ms: number;
  reqHeaders: [string, string][];
  reqBody: string;
  respHeaders: [string, string][];
  respBody: string;
  /** Response body size, or the transferred size when it was streamed. */
  bytes: number;
  error: string | null;
}
