<script setup lang="ts">
import { computed, onActivated, onDeactivated, onMounted, ref, watch } from "vue";

import { motion } from "motion-v";
import { barTransition, rowEnter } from "@/lib/motion";
import Icon from "@/components/Icon.vue";
import ChunkFooter from "@/components/ChunkFooter.vue";
import EmptyState from "@/components/EmptyState.vue";
import Segmented from "@/components/Segmented.vue";
import Modal from "@/components/Modal.vue";
import { api } from "@/lib/backend";
import { openFile, revealPath } from "@/lib/host";
import { PROVIDERS, type TransferTask } from "@/lib/types";
import { errText, formatSize, formatSpeed, formatEta, taskErrorText } from "@/lib/format";
import { useChunkedRows } from "@/lib/progressive";
import { app, forgetTransfers, refreshTransfers, toast } from "@/store/app";

/**
 * Two independent axes, as two rows of tabs:
 *   kind   — all / uploads / downloads
 *   status — all / in progress / finished (done, failed and canceled alike)
 */
const kindFilter = ref<"all" | "upload" | "download" | "cross">("all");
const statusFilter = ref<"all" | "active" | "waiting" | "failed" | "done">("all");

/** Free-text filter: file name or drive name. */
const query = ref("");

const ACTIVE = ["running", "hashing", "queued", "paused"];
const FINISHED = ["done", "failed", "canceled"];

const all = computed(() => app.transfers);

/**
 * Order: what is moving now, then what waits, then what is over — newest first
 * inside each group. Rows therefore move up as they start and sink once they
 * finish, instead of the list being chronological only.
 */
const STATUS_RANK: Record<string, number> = {
  running: 0,
  hashing: 0,
  queued: 1,
  paused: 1,
};
const rank = (status: string) => STATUS_RANK[status] ?? 2;

const WAITING = ["queued", "paused"];

const visible = computed(() => {
  const list = [...all.value];
  list.sort((a, b) => rank(a.status) - rank(b.status) || b.createdAt - a.createdAt);
  const needle = query.value.trim().toLowerCase();
  return list.filter((task) => {
    if (kindFilter.value === "cross" && !isCross(task)) return false;
    else if (kindFilter.value === "upload" && task.kind !== "upload") return false;
    else if (kindFilter.value === "download" && !isDownload(task)) return false;
    if (statusFilter.value === "active" && !ACTIVE.includes(task.status)) return false;
    if (statusFilter.value === "waiting" && !WAITING.includes(task.status)) return false;
    if (statusFilter.value === "failed" && task.status !== "failed") return false;
    if (statusFilter.value === "done" && task.status !== "done") return false;
    if (!needle) return true;
    return (
      task.name.toLowerCase().includes(needle) ||
      providerName(task).toLowerCase().includes(needle)
    );
  });
});

/**
 * One line that answers "how much longer", without opening any row: what is
 * moving, what is queued behind it, and how much data is still on the wire.
 */
const summary = computed(() => {
  const live = all.value.filter((t) => t.status === "running" || t.status === "hashing");
  const speed = live.reduce((sum, t) => sum + (t.speed || 0), 0);
  const waiting = all.value.filter((t) => WAITING.includes(t.status)).length;
  const failed = all.value.filter((t) => t.status === "failed").length;
  const left = live.reduce(
    (sum, t) => sum + Math.max(0, (t.size || 0) - (t.transferred || 0)),
    0,
  );
  return {
    live: live.length,
    waiting,
    failed,
    speed,
    left,
    eta: speed > 0 ? left / speed : 0,
  };
});

/**
 * A queued task with a `retryAt` was parked by the auto-retry supervisor; the
 * row counts down to the moment it starts again.
 */
const clock = ref(Date.now());
let clockTimer: number | undefined;

function retryHint(task: TransferTask): string {
  if (task.status !== "queued" || !task.retryAt) return "";
  const left = Math.max(0, Math.ceil((task.retryAt - clock.value) / 1000));
  if (left <= 0) return "马上继续";
  return `${left} 秒后自动继续`;
}

function syncClock() {
  const needed = all.value.some((t) => t.status === "queued" && t.retryAt);
  if (needed && clockTimer === undefined) {
    clockTimer = window.setInterval(() => {
      clock.value = Date.now();
    }, 1000);
  } else if (!needed && clockTimer !== undefined) {
    window.clearInterval(clockTimer);
    clockTimer = undefined;
  }
}

watch(all, syncClock, { immediate: true });

onDeactivated(() => {
  if (clockTimer !== undefined) {
    window.clearInterval(clockTimer);
    clockTimer = undefined;
  }
});

/** Right-click menu: the actions that belong to one specific row. */
const menu = ref<{ task: TransferTask; x: number; y: number } | null>(null);

function openMenu(ev: MouseEvent, task: TransferTask) {
  // Keep the menu inside the window: opening it near the right edge used to
  // clip the labels.
  const width = 178;
  const height = 196;
  menu.value = {
    task,
    x: Math.min(ev.clientX, window.innerWidth - width - 8),
    y: Math.min(ev.clientY, window.innerHeight - height - 8),
  };
}

function closeMenu() {
  menu.value = null;
}

async function togglePin(task: TransferTask) {
  closeMenu();
  try {
    await api.transferPin(task.id, !task.pinned);
    toast(task.pinned ? "已取消置顶" : "已置顶，会优先开始", "success");
  } catch (err) {
    toast(errText(err), "error");
  }
}

async function copyPath(task: TransferTask) {
  closeMenu();
  try {
    await navigator.clipboard.writeText(task.localPath);
    toast("已复制路径", "success");
  } catch {
    toast("复制失败，剪贴板不可用", "error");
  }
}

async function revealTask(task: TransferTask) {
  closeMenu();
  try {
    await revealPath(task.localPath);
  } catch (err) {
    toast(errText(err), "error");
  }
}

async function removeOne(task: TransferTask) {
  closeMenu();
  await runRemove([task]);
}

async function resumeOne(task: TransferTask) {
  closeMenu();
  if (task.status === "paused") {
    try {
      await api.transferRetry(task.id);
    } catch (err) {
      toast(errText(err), "error");
    }
    return;
  }
  await pause(task);
}

/** Keyboard: the same actions without reaching for the mouse. */
function onKey(ev: KeyboardEvent) {
  const target = ev.target as HTMLElement | null;
  const typing =
    !!target &&
    (target.tagName === "INPUT" || target.tagName === "TEXTAREA" || target.isContentEditable);
  if (ev.ctrlKey && ev.key.toLowerCase() === "a" && !typing) {
    ev.preventDefault();
    toggleSelectAll();
    return;
  }
  if (ev.ctrlKey && ev.key.toLowerCase() === "f") {
    ev.preventDefault();
    const input = document.querySelector<HTMLInputElement>(".filters .search input");
    input?.focus();
    input?.select();
    return;
  }
  if (typing) return;
  if (ev.key === "Delete" && picked.value.length) {
    ev.preventDefault();
    void bulk("remove");
    return;
  }
  if (ev.key === " " && picked.value.length) {
    ev.preventDefault();
    const anyMoving = picked.value.some((t) => t.status === "running" || t.status === "hashing");
    void bulk(anyMoving ? "pause" : "resume");
  }
  if (ev.key === "Escape") closeMenu();
}

onActivated(() => window.addEventListener("keydown", onKey));
onDeactivated(() => window.removeEventListener("keydown", onKey));

/** Rows the user chose to draw as a dense table. */
const compact = computed(() => (app.settings?.transferDensity ?? "card") === "compact");

/**
 * Only the first chunk is mounted; a folder download can add thousands of rows
 * in one go and WebKitGTK stalls laying them all out at once.
 */
const {
  rows: pagedRows,
  rest,
  more,
  onScroll,
} = useChunkedRows(visible, {
  resetKey: () => `${kindFilter.value}|${statusFilter.value}`,
});

/** Ids ticked for a batch action. */
const selected = ref<Set<string>>(new Set());
const picked = computed(() => visible.value.filter((task) => selected.value.has(task.id)));
const selectedAll = computed(
  () => visible.value.length > 0 && picked.value.length === visible.value.length,
);

function toggleSelect(task: TransferTask) {
  const next = new Set(selected.value);
  if (next.has(task.id)) next.delete(task.id);
  else next.add(task.id);
  selected.value = next;
}

function toggleSelectAll() {
  selected.value = selectedAll.value ? new Set() : new Set(visible.value.map((t) => t.id));
}

function clearSelection() {
  selected.value = new Set();
}

/** Only downloads and cross-drive jobs can pick up where they stopped. */
function canResume(task: TransferTask) {
  return isDownload(task) || isCross(task);
}

const bulkBusy = ref(false);

/**
 * One IPC call for the whole selection.
 *
 * Doing it per task meant thousands of round trips and thousands of events; the
 * backend pauses/cancels in one pass and announces the batch once.
 */
async function bulk(action: "pause" | "cancel" | "remove" | "resume") {
  const list = picked.value;
  if (!list.length || bulkBusy.value) return;
  bulkBusy.value = true;
  try {
    if (action === "resume") {
      const runnable = list.filter(canResume).map((t) => t.id);
      const skipped = list.length - runnable.length;
      if (!runnable.length) {
        toast("选中的任务都不能续传，上传任务需要重新上传", "error");
        return;
      }
      const n = await api.transferBulk(runnable, "resume");
      toast(
        `已继续 ${n} 项${skipped ? `，另有 ${skipped} 项不支持续传` : ""}`,
        "success",
      );
      return;
    }
    if (action === "remove") {
      await runRemove(list);
      return;
    }
    const ids = list.map((t) => t.id);
    const n = await api.transferBulk(ids, action);
    if (action === "pause") {
      toast(n ? `已暂停 ${n} 项` : "选中的任务当前都不在运行", "success");
    } else {
      toast(n ? `已取消 ${n} 项` : "选中的任务当前都不在运行", "success");
    }
  } catch (err) {
    toast(errText(err), "error");
  } finally {
    bulkBusy.value = false;
  }
}

const counts = computed(() => ({
  active: all.value.filter((t) => ACTIVE.includes(t.status)).length,
  waiting: all.value.filter((t) => WAITING.includes(t.status)).length,
  failed: all.value.filter((t) => t.status === "failed").length,
  upload: all.value.filter((t) => t.kind === "upload").length,
  download: all.value.filter((t) => isDownload(t)).length,
  cross: all.value.filter(isCross).length,
}));

/** Cross-drive jobs have their own kind: they download *and* upload. */
function isCross(task: TransferTask) {
  return task.kind === "copy" || task.kind === "move";
}

function isDownload(task: TransferTask) {
  return task.kind === "download" || task.kind === "folder";
}

/** A whole folder downloaded as one row. */
function isFolder(task: TransferTask) {
  return task.kind === "folder";
}

/** A whole local folder uploaded as one row. */
function isFolderUpload(task: TransferTask) {
  return task.kind === "upload" && !!task.uploadDir;
}

/** Either direction: a row that stands for many files. */
function isFolderish(task: TransferTask) {
  return isFolder(task) || isFolderUpload(task);
}

/** Colour of the speed readout: blue while uploading, dim while downloading. */
function speedClass(task: TransferTask) {
  return task.kind === "upload" ? "task-speed task-speed--up" : "task-speed task-speed--down";
}

function kindLabel(task: TransferTask) {
  if (isCross(task)) return task.kind === "copy" ? "跨盘复制" : "跨盘移动";
  if (isFolderish(task)) return "文件夹";
  return task.kind === "download" ? "下载" : "上传";
}

/** Logo + name of the drive a task belongs to (empty for share downloads). */
function providerLogo(task: TransferTask): string | undefined {
  return PROVIDERS.find((p) => p.id === task.provider)?.logo;
}

function providerName(task: TransferTask): string {
  return PROVIDERS.find((p) => p.id === task.provider)?.name ?? "";
}

function percent(task: TransferTask) {
  // While the file is being read (hashing) the upload itself has not moved any
  // bytes yet, so `transferred` is still 0 and the bar used to sit at full with
  // an indeterminate shimmer. Show what has actually been read instead.
  const prepared = task.prepared ?? 0;
  if (task.status === "hashing" && prepared > 0 && task.size > 0) {
    return Math.min(100, Math.round((prepared / task.size) * 100));
  }
  if (!task.size) return task.status === "done" ? 100 : 0;
  return Math.min(100, Math.round((task.transferred / task.size) * 100));
}

/** Bytes read so far while the file is still being prepared. */
function preparedSize(task: TransferTask) {
  return task.status === "hashing" ? (task.prepared ?? 0) : 0;
}

/**
 * "256 线程 · 38/183 片", or empty when the transfer is not segmented.
 *
 * The connection count is the number the engine actually has open, which is the
 * per-account budget (or however many pieces are left, whichever is smaller) —
 * not what the drive would allow in theory.
 */
function poolLabel(task: TransferTask): string {
  const connections = task.connections ?? 0;
  const segments = task.segments ?? 0;
  if (connections <= 0 && segments <= 0) return "";
  const parts: string[] = [];
  if (connections > 0) parts.push(`${connections} 线程`);
  if (segments > 0) parts.push(`${task.segmentsDone ?? 0}/${segments} 片`);
  return parts.join(" · ");
}

function statusLabel(task: TransferTask) {
  switch (task.status) {
    case "queued":
      if (task.attempts) return `第 ${task.attempts} 次重试`;
      return "排队中";
    case "paused":
      return "已暂停";
    case "hashing":
      // Baidu hashes the whole file before the first byte goes up, which can
      // take as long as the upload itself on a big file. "校验中" made that
      // look like the transfer was stuck checking integrity.
      return task.kind === "download" ? "校验中" : "预处理中";
    case "running":
      if (isCross(task)) return task.kind === "copy" ? "复制中" : "移动中";
      // A folder is walking and downloading at the same time; before the first
      // file shows up there is nothing to count, so say what it is doing.
      if (isFolderish(task)) {
        if (task.listing) return "统计中";
        return isFolder(task) ? "下载中" : "上传中";
      }
      return task.kind === "download" ? "下载中" : "上传中";
    case "done":
      return task.rapid ? "秒传完成" : "已完成";
    case "failed":
      return "失败";
    case "canceled":
      return "已取消";
    default:
      return task.status;
  }
}

async function pause(task: TransferTask) {
  try {
    await api.transferPause(task.id);
  } catch (err) {
    toast(errText(err), "error");
  }
}

/**
 * Removal has two meanings and only one of them is safe to assume.
 *
 * An unfinished task owns nothing but a `.part` placeholder, so dropping it is
 * free. A finished one owns a real file on disk — the user may still want it,
 * and the app cannot know that for them. So: ask, and let a batch remember the
 * answer, or selecting a hundred rows would mean a hundred dialogs.
 */
const removeAsk = ref<{ task: TransferTask; queue: TransferTask[] } | null>(null);
const removeRest = ref(true);
let removeMemory: boolean | null = null;

async function runRemove(tasks: TransferTask[]) {
  removeMemory = null;
  removeAsk.value = null;
  await nextRemove([...tasks]);
}

async function nextRemove(queue: TransferTask[]) {
  const head = queue.shift();
  if (!head) return;
  if (removeMemory !== null) {
    await applyRemove([head], removeMemory);
    return nextRemove(queue);
  }
  if (head.status !== "done") {
    // Nothing finished: the placeholders and partial trees go without asking.
    await applyRemove([head], true);
    return nextRemove(queue);
  }
  removeAsk.value = { task: head, queue };
}

async function confirmRemove(purgeLocal: boolean) {
  const ask = removeAsk.value;
  if (!ask) return;
  if (removeRest.value) removeMemory = purgeLocal;
  removeAsk.value = null;
  await applyRemove([ask.task], purgeLocal);
  await nextRemove(ask.queue);
}

function cancelRemove() {
  removeAsk.value = null;
}

const limitAsk = ref<TransferTask | null>(null);
const limitDraft = ref("");

function openLimit(task: TransferTask) {
  closeMenu();
  limitAsk.value = task;
  limitDraft.value = task.limitKbps ? String(task.limitKbps) : "";
}

async function applyLimit(kbps: number | null) {
  const task = limitAsk.value;
  if (!task) return;
  limitAsk.value = null;
  try {
    const next = await api.transferLimit(task.id, kbps);
    app.transfers = app.transfers.map((row) => (row.id === next.id ? next : row));
    toast(
      kbps
        ? `已把「${task.name}」限速为 ${kbps} KB/s`
        : `已取消「${task.name}」的限速`,
      "success",
    );
  } catch (err) {
    toast(errText(err), "error");
  }
}

function commitLimit() {
  const raw = limitDraft.value.trim();
  const kbps = Math.round(Number(raw));
  if (!raw || !Number.isFinite(kbps) || kbps <= 0) {
    void applyLimit(null);
    return;
  }
  void applyLimit(kbps);
}

async function applyRemove(tasks: TransferTask[], purgeLocal: boolean) {
  const ids = tasks.map((task) => task.id);
  try {
    if (ids.length === 1) await api.transferRemove(ids[0], purgeLocal);
    else await api.transferBulk(ids, "remove", purgeLocal);
    forgetTransfers(ids);
    clearSelection();
  } catch (err) {
    toast(errText(err), "error");
  }
}

/** Path shown in the confirm dialog: a folder task owns the whole tree. */
const removeTarget = computed(() => removeAsk.value?.task.localPath ?? "");

// ------------------------------------------------------------ expand a folder ---

/** Which folder row is unfolded, and the files it is working on right now. */
const expanded = ref<string | null>(null);
const children = ref<TransferTask[]>([]);
let childTimer: ReturnType<typeof setInterval> | undefined;

async function loadChildren() {
  const id = expanded.value;
  if (!id) return;
  try {
    children.value = await api.transferChildren(id);
  } catch {
    children.value = [];
  }
}

/** The files worth showing: the ones being fetched now, the ones waiting
 *  for a download slot (queued — their link may already be parsed), and the
 *  ones that gave up, so a failure can be pointed at instead of only counted.
 *  Showing the queued ones keeps the expanded list from looking empty while a
 *  folder is midway through. */
const activeKids = computed(() => {
  const shown = children.value.filter((kid) =>
    ["queued", "running", "hashing", "failed", "canceled"].includes(kid.status),
  );
  const rank = (kid: TransferTask) =>
    kid.status === "failed" || kid.status === "canceled"
      ? 2
      : kid.status === "queued"
        ? 0
        : 1;
  return shown.sort((a, b) => rank(b) - rank(a) || a.name.localeCompare(b.name));
});

const failedKids = computed(() =>
  activeKids.value.filter((kid) => kid.status === "failed" || kid.status === "canceled"),
);

/** Skip one file: its task is cancelled, the folder keeps going. */
async function skipKid(kid: TransferTask) {
  try {
    await api.transferCancel(kid.id);
    toast(`已跳过「${kid.name}」`, "success");
    await loadChildren();
  } catch (err) {
    toast(errText(err), "error");
  }
}

/** Ask the folder to fetch one failed file again. */
async function retryKid(kid: TransferTask) {
  try {
    await api.transferRetry(kid.id);
    toast("正在重新下载这个文件", "success");
    await loadChildren();
  } catch (err) {
    toast(errText(err), "error");
  }
}

function stopChildren() {
  if (childTimer !== undefined) clearInterval(childTimer);
  childTimer = undefined;
  children.value = [];
}

function collapse() {
  expanded.value = null;
  stopChildren();
}

async function toggleExpand(task: TransferTask) {
  if (expanded.value === task.id) {
    collapse();
    return;
  }
  expanded.value = task.id;
  children.value = [];
  await loadChildren();
  stopChildren();
  expanded.value = task.id;
  // Children are hidden from the event stream on purpose — a big folder has
  // thousands of them and each event would re-render this list. The open row
  // polls instead, and only while it is open.
  childTimer = setInterval(loadChildren, 600);
}

onDeactivated(collapse);

async function retry(task: TransferTask) {
  try {
    await api.transferRetry(task.id);
    toast("已重新开始，接着上次的进度继续", "success");
  } catch (err) {
    toast(errText(err), "error");
  }
}

async function clearFinished() {
  try {
    await api.transferClear();
    toast("已清除完成的传输", "success");
  } catch (err) {
    toast(errText(err), "error");
  }
}

async function reveal(task: TransferTask) {
  const ok = await revealPath(task.localPath);
  if (!ok) toast("无法打开文件管理器", "error");
}

async function open(task: TransferTask) {
  const ok = await openFile(task.localPath);
  if (!ok) toast("无法打开文件", "error");
}

const anyFinished = computed(() =>
  all.value.some((t) => ["done", "failed", "canceled"].includes(t.status)),
);

onMounted(() => {
  void refreshTransfers().catch(() => {});
});

// Kept alive between sidebar switches, so re-sync whenever the tab regains focus.
onActivated(() => {
  void refreshTransfers().catch(() => {});
});
</script>

<template>
  <section class="transfers">
    <header class="head">
      <div>
        <h1 class="title">传输列表</h1>
        <p class="sub">
          {{ counts.active ? `${counts.active} 项进行中` : "暂无进行中的传输" }}
        </p>
      </div>
      <button class="btn btn--ghost" :disabled="!anyFinished" @click="clearFinished">
        <Icon name="trash" :size="14" />
        <span>清除已完成</span>
      </button>
    </header>

    <div class="filters">
      <Segmented
        v-model="kindFilter"
        :options="[
          { value: 'all', label: '全部' },
          { value: 'upload', label: '上传' },
          { value: 'download', label: '下载' },
          ...(counts.cross ? [{ value: 'cross', label: '跨盘' }] : []),
        ]"
      />
      <Segmented
        v-model="statusFilter"
        :options="[
          { value: 'all', label: '全部' },
          { value: 'active', label: '进行中' },
          { value: 'waiting', label: counts.waiting ? `等待 ${counts.waiting}` : '等待' },
          { value: 'failed', label: counts.failed ? `失败 ${counts.failed}` : '失败' },
          { value: 'done', label: '已完成' },
        ]"
      />
      <label class="search">
        <Icon name="search" :size="13" />
        <input v-model="query" type="search" placeholder="搜索文件名或网盘" spellcheck="false" />
      </label>
      <label v-if="visible.length" class="pick pick--all">
        <input type="checkbox" :checked="selectedAll" @change="toggleSelectAll" />
        <span>全选 {{ visible.length }} 项</span>
      </label>
    </div>

    <div v-if="summary.live || summary.waiting || summary.failed" class="summary">
      <span v-if="summary.live" class="summary-item">
        <span class="mono">{{ formatSpeed(summary.speed) }}</span>
        <span class="summary-hint">合计速度</span>
      </span>
      <span v-if="summary.live" class="summary-item">
        <span class="mono">{{ formatSize(summary.left) }}</span>
        <span class="summary-hint">剩余数据</span>
      </span>
      <span v-if="summary.live && summary.eta > 0" class="summary-item">
        <span class="mono">{{ formatEta(summary.left, summary.speed) }}</span>
        <span class="summary-hint">预计剩余</span>
      </span>
      <span class="summary-item">
        <span class="mono">{{ summary.live }}</span>
        <span class="summary-hint">进行中</span>
      </span>
      <span v-if="summary.waiting" class="summary-item">
        <span class="mono">{{ summary.waiting }}</span>
        <span class="summary-hint">等待</span>
      </span>
      <span v-if="summary.failed" class="summary-item summary-item--bad">
        <span class="mono">{{ summary.failed }}</span>
        <span class="summary-hint">失败</span>
      </span>
    </div>

    <div v-if="picked.length" class="bulk">
      <span class="bulk-count">已选 {{ picked.length }} 项</span>
      <button class="btn btn--ghost bulk-btn" :disabled="bulkBusy" @click="bulk('pause')">
        暂停
      </button>
      <button class="btn btn--ghost bulk-btn" :disabled="bulkBusy" @click="bulk('resume')">
        继续
      </button>
      <button class="btn btn--ghost bulk-btn" :disabled="bulkBusy" @click="bulk('remove')">
        删除
      </button>
      <button class="btn btn--ghost bulk-btn" @click="clearSelection">取消选择</button>
    </div>

    <div class="body" @scroll.passive="onScroll">
      <div v-if="!visible.length" class="state">
        <EmptyState
          icon="arrow-down"
          title="还没有传输任务"
          description="在文件页双击文件即可开始下载，拖拽本地文件到窗口即可上传。"
        />
      </div>

      <div v-else class="tasks" :class="{ 'tasks--compact': compact }">
        <motion.article
          v-for="(task, i) in pagedRows"
          :key="task.id"
          class="task"
          :class="[`task--${task.status}`, { 'task--pinned': task.pinned }]"
          v-bind="rowEnter(i)"
          @contextmenu.prevent="openMenu($event, task)"
        >
          <label class="pick" @click.stop>
            <input
              type="checkbox"
              :checked="selected.has(task.id)"
              @change="toggleSelect(task)"
            />
          </label>
          <div class="task-glyph">
            <Icon
              :name="
                isCross(task)
                  ? 'arrow-up-down'
                  : isFolderish(task)
                    ? 'folder'
                    : task.kind === 'download'
                      ? 'download'
                      : 'upload'
              "
              :size="15"
              :stroke="1.7"
            />
          </div>

          <div class="task-main">
            <div class="task-line">
              <img
                v-if="providerLogo(task)"
                class="task-badge"
                :src="providerLogo(task)"
                :alt="providerName(task)"
                :title="providerName(task)"
                draggable="false"
              />
              <span class="task-name truncate" :title="task.name">{{ task.name }}</span>
              <Icon
                v-if="task.pinned"
                class="task-pin"
                name="arrow-up"
                :size="11"
                :stroke="2"
                title="已置顶"
              />
              <span class="task-state">{{ statusLabel(task) }}</span>
              <span v-if="retryHint(task)" class="task-state task-state--retry">{{
                retryHint(task)
              }}</span>
              <span v-if="isCross(task)" class="task-kind">{{ kindLabel(task) }}</span>
            </div>

            <div class="task-bar">
              <motion.div
                class="task-bar-fill"
                :class="{ 'task-bar-fill--prep': task.status === 'hashing' }"
                :animate="{ width: `${percent(task)}%` }"
                :transition="barTransition"
              />
            </div>

            <div class="task-meta">
              <span class="mono">
                {{ formatSize(task.transferred + preparedSize(task)) }} /
                {{ formatSize(task.size) }}
              </span>
              <template v-if="isFolderish(task)">
                <span class="dot">·</span>
                <span class="mono">
                  {{ task.childrenDone ?? 0 }} / {{ task.childrenTotal ?? 0 }} 个文件
                </span>
                <span v-if="task.listing" class="dot">·</span>
                <span v-if="task.listing" class="task-pool">
                  <Icon name="loader" :size="11" spin /> 统计中
                </span>
                <template v-if="task.childrenFailed">
                  <span class="dot">·</span>
                  <span class="task-error">{{ task.childrenFailed }} 个文件失败</span>
                </template>
              </template>
              <template v-if="task.status === 'running'">
                <span class="dot">·</span>
                <span class="mono" :class="speedClass(task)">{{ formatSpeed(task.speed) }}</span>
                <span class="dot">·</span>
                <span class="mono">{{ formatEta(task.size - task.transferred, task.speed) || "—" }}</span>
                <template v-if="task.limitKbps">
                  <span class="dot">·</span>
                  <span class="mono task-limit">限速 {{ task.limitKbps }} KB/s</span>
                </template>
                <template v-if="poolLabel(task)">
                  <span class="dot">·</span>
                  <span class="mono task-pool">{{ poolLabel(task) }}</span>
                </template>
              </template>
              <template v-else-if="task.status === 'failed' && task.error">
                <span class="dot">·</span>
                <span class="task-error truncate" :title="task.error">
                  {{ taskErrorText(task.error ?? "") }}
                </span>
              </template>
            </div>
          </div>

          <div class="task-actions">
            <button
              v-if="['running', 'hashing', 'queued'].includes(task.status)"
              class="icon-btn"
              title="暂停"
              @click="pause(task)"
            >
              <Icon name="pause" :size="14" />
            </button>
            <button
              v-if="isFolderish(task)"
              class="icon-btn"
              :title="
                expanded === task.id
                  ? '收起文件明细'
                  : isFolder(task)
                    ? '查看正在下载的文件'
                    : '查看正在上传的文件'
              "
              @click="toggleExpand(task)"
            >
              <Icon :name="expanded === task.id ? 'chevron-down' : 'list'" :size="14" />
            </button>
            <button
              v-if="['running', 'hashing', 'queued', 'paused'].includes(task.status)"
              class="icon-btn"
              title="停止并移除任务（未完成的文件会一并删除）"
              @click="runRemove([task])"
            >
              <Icon name="x" :size="14" />
            </button>
            <button
              v-if="task.status === 'done' && task.kind === 'download'"
              class="icon-btn"
              title="打开文件"
              @click="open(task)"
            >
              <Icon name="file" :size="14" />
            </button>
            <button
              v-if="task.status === 'done' && isDownload(task)"
              class="icon-btn"
              title="在文件夹中显示"
              @click="reveal(task)"
            >
              <Icon name="folder" :size="14" />
            </button>
            <button
              v-if="
                (isDownload(task) || isCross(task) || isFolderUpload(task)) &&
                ['failed', 'canceled', 'paused'].includes(task.status)
              "
              class="icon-btn"
              :title="
                isCross(task)
                  ? '继续传输'
                  : isFolder(task)
                    ? '继续下载（已下好的文件会跳过）'
                    : isFolderUpload(task)
                      ? '继续上传（已传好的文件会跳过）'
                      : '继续下载（断点续传）'
              "
              @click="retry(task)"
            >
              <Icon name="play" :size="14" />
            </button>
            <button
              v-if="['done', 'failed', 'canceled'].includes(task.status)"
              class="icon-btn"
              title="移除任务"
              @click="runRemove([task])"
            >
              <Icon name="trash" :size="14" />
            </button>
          </div>

          <div v-if="expanded === task.id" class="kids">
            <p v-if="activeKids.length === 0" class="kids-empty">
              {{
                task.listing
                  ? "正在统计文件夹…"
                  : isFolderUpload(task)
                    ? "没有正在上传的文件"
                    : "没有正在下载的文件"
              }}
            </p>
            <p v-else-if="failedKids.length > 0" class="kids-summary">
              {{ failedKids.length }} 个文件没完成，可以逐个重试或跳过
            </p>
            <div
              v-for="kid in activeKids"
              :key="kid.id"
              class="kid"
              :class="{ 'kid--bad': kid.status === 'failed' || kid.status === 'canceled' }"
            >
              <div class="kid-head">
                <span class="kid-name truncate" :title="kid.name">{{ kid.name }}</span>
                <span v-if="kid.status === 'queued'" class="kid-state">排队中</span>
                <span class="kid-size mono">
                  {{
                    kid.status === "failed" || kid.status === "canceled"
                      ? formatSize(kid.transferred)
                      : `${formatSize(kid.transferred)} / ${formatSize(kid.size)}`
                  }}
                </span>
                <button
                  v-if="['queued', 'running', 'hashing'].includes(kid.status)"
                  class="kid-act"
                  type="button"
                  title="跳过这个文件，不再下载它"
                  aria-label="跳过这个文件"
                  @click.stop="skipKid(kid)"
                >
                  <Icon name="x" :size="12" />
                </button>
                <button
                  v-else
                  class="kid-act kid-act--retry"
                  type="button"
                  title="重新下载这个文件"
                  aria-label="重新下载这个文件"
                  @click.stop="retryKid(kid)"
                >
                  <Icon name="refresh" :size="12" />
                </button>
              </div>
              <div v-if="kid.status !== 'failed' && kid.status !== 'canceled'" class="kid-bar">
                <div
                  class="kid-bar-fill"
                  :style="{ width: `${kid.size ? Math.min(100, (kid.transferred / kid.size) * 100) : 0}%` }"
                />
              </div>
              <p v-else class="kid-error">
                {{ kid.status === "canceled" ? "已跳过这个文件" : taskErrorText(kid.error ?? "") }}
              </p>
            </div>
          </div>
        </motion.article>

        <ChunkFooter :mounted="pagedRows.length" :rest="rest" noun="传输" @more="more()" />
      </div>

      <Modal
        :open="removeAsk !== null"
        title="移除任务"
        :width="430"
        @close="cancelRemove"
      >
        <p class="rm-text">
          <b>{{ removeAsk?.task.name }}</b> 已经下载完成，本地文件还在：
        </p>
        <p class="rm-path mono" :title="removeTarget">{{ removeTarget }}</p>
        <p class="rm-hint">
          只移除记录不会动这个文件；移除并删除会把它从磁盘上删掉（无法恢复）。
        </p>
        <label v-if="(removeAsk?.queue.length ?? 0) > 0" class="rm-remember">
          <input v-model="removeRest" type="checkbox" />
          <span>对剩下的 {{ removeAsk?.queue.length }} 项都这样处理</span>
        </label>
        <template #footer>
          <button class="btn" @click="cancelRemove">取消</button>
          <button class="btn btn--danger" @click="confirmRemove(true)">移除并删除文件</button>
          <button class="btn btn--solid" @click="confirmRemove(false)">只移除记录</button>
        </template>
      </Modal>

      <Modal
        :open="limitAsk !== null"
        title="单任务限速"
        :width="400"
        @close="limitAsk = null"
      >
        <p class="rm-text"><b>{{ limitAsk?.name }}</b></p>
        <div class="lim-row">
          <input v-model="limitDraft" class="lim-input mono" inputmode="numeric" placeholder="留空 = 不限速" />
          <span class="lim-unit">KB/s</span>
        </div>
        <div class="lim-chips">
          <button class="lim-chip" @click="applyLimit(null)">不限速</button>
          <button v-for="n in [256, 512, 1024, 2048]" :key="n" class="lim-chip" @click="applyLimit(n)">
            {{ n >= 1024 ? `${n / 1024} MB/s` : `${n} KB/s` }}
          </button>
        </div>
        <p class="rm-hint">
          只作用于这一条任务。正在传输的文件会在下次继续时按新速度跑。
        </p>
        <template #footer>
          <button class="btn" @click="limitAsk = null">取消</button>
          <button class="btn btn--solid" @click="commitLimit">保存</button>
        </template>
      </Modal>
    </div>

    <!-- right-click menu: actions that belong to one row. Teleported to the
         body because the row lives inside a transformed wrapper, which turns
         `position: fixed` into "fixed inside that element" — that is what put
         the menu away from the pointer. -->
    <Teleport to="body">
    <div v-if="menu" class="menu-scrim" @click="closeMenu" @contextmenu.prevent="closeMenu">
      <div class="menu" :style="{ left: `${menu.x}px`, top: `${menu.y}px` }" @click.stop>
        <button class="menu-item" @click="togglePin(menu.task)">
          <Icon name="arrow-up" :size="13" />
          <span>{{ menu.task.pinned ? "取消置顶" : "置顶，优先开始" }}</span>
        </button>
        <button
          v-if="menu.task.status === 'running' || menu.task.status === 'hashing'"
          class="menu-item"
          @click="resumeOne(menu.task)"
        >
          <Icon name="pause" :size="13" />
          <span>暂停</span>
        </button>
        <button
          v-else-if="menu.task.status === 'paused'"
          class="menu-item"
          @click="resumeOne(menu.task)"
        >
          <Icon name="play" :size="13" />
          <span>继续</span>
        </button>
        <button class="menu-item" @click="copyPath(menu.task)">
          <Icon name="copy" :size="13" />
          <span>复制路径</span>
        </button>
        <button class="menu-item" @click="revealTask(menu.task)">
          <Icon name="external" :size="13" />
          <span>在文件夹中显示</span>
        </button>
        <button class="menu-item" @click="openLimit(menu.task)">
          <Icon name="gauge" :size="13" />
          <span>限速…</span>
          <span class="menu-note">{{ menu.task.limitKbps ? menu.task.limitKbps + " KB/s" : "不限速" }}</span>
        </button>
        <div class="menu-sep" />
        <button class="menu-item menu-item--bad" @click="removeOne(menu.task)">
          <Icon name="trash" :size="13" />
          <span>移除任务</span>
        </button>
      </div>
    </div>
    </Teleport>
  </section>
</template>

<style scoped>
.task--pinned {
  box-shadow: inset 2px 0 0 var(--up);
}
.task-pin {
  flex: none;
  color: var(--up);
}
.task-limit {
  color: var(--up);
}
.menu-note {
  margin-left: auto;
  color: var(--text-3);
  font-size: 11.8px;
}
.lim-row {
  display: flex;
  align-items: center;
  gap: 8px;
  margin: 12px 0 10px;
}
.lim-input {
  flex: 1 1 auto;
  min-width: 0;
  padding: 7px 10px;
  border: 1px solid var(--line);
  border-radius: 9px;
  background: var(--bg-input, transparent);
  color: var(--text);
  font-size: 13px;
}
.lim-unit {
  color: var(--text-3);
  font-size: 12px;
}
.lim-chips {
  display: flex;
  flex-wrap: wrap;
  gap: 6px;
}
.lim-chip {
  padding: 4px 9px;
  border: 1px solid var(--line);
  border-radius: 999px;
  background: transparent;
  color: var(--text-2);
  font-size: 12px;
  cursor: pointer;
}
.lim-chip:hover {
  border-color: var(--fill);
  color: var(--text);
}
.menu-scrim {
  position: fixed;
  inset: 0;
  z-index: 40;
}
.menu {
  position: fixed;
  min-width: 178px;
  padding: 4px;
  border-radius: var(--radius-md);
  background: var(--bg);
  border: 1px solid var(--line-strong);
  box-shadow: 0 12px 28px rgb(0 0 0 / 18%);
}
.menu-item {
  display: flex;
  align-items: center;
  gap: 8px;
  width: 100%;
  padding: 7px 9px;
  border: 0;
  border-radius: var(--radius-sm);
  background: transparent;
  color: var(--text-1);
  font-size: 12px;
  text-align: left;
  cursor: pointer;
}
.menu-item:hover {
  background: var(--bg-sunken);
}
.menu-item--bad {
  color: var(--danger, #e0554f);
}
.menu-sep {
  height: 1px;
  margin: 4px 6px;
  background: var(--line);
}
.transfers {
  display: flex;
  flex-direction: column;
  height: 100%;
  min-width: 0;
  background: var(--bg);
}
.head {
  display: flex;
  align-items: flex-start;
  justify-content: space-between;
  gap: 16px;
  padding: 22px 24px 6px;
}
.title {
  margin: 0;
  font-size: 17px;
  font-weight: 580;
  letter-spacing: -0.015em;
}
.sub {
  margin: 3px 0 0;
  font-size: 12px;
  color: var(--text-3);
}
.filters {
  display: flex;
  align-items: center;
  gap: 10px;
  padding: 12px 24px 14px;
  flex-wrap: wrap;
}
/* "How much longer" at a glance: one line of numbers above the list. */
.summary {
  display: flex;
  align-items: baseline;
  gap: 16px;
  flex-wrap: wrap;
  margin: 0 24px 10px;
  padding: 0 2px 2px;
  font-size: 11.5px;
  color: var(--text-2);
}
.summary-item {
  display: inline-flex;
  align-items: baseline;
  gap: 5px;
}
.summary-hint {
  color: var(--text-3);
}
.summary-item--bad .mono {
  color: var(--danger, #e0554f);
}
.search {
  display: inline-flex;
  align-items: center;
  gap: 6px;
  height: 28px;
  padding: 0 9px;
  border-radius: var(--radius-sm);
  background: var(--bg-sunken);
  box-shadow: inset 0 0 0 1px var(--line);
  color: var(--text-3);
}
.search input {
  width: 168px;
  border: 0;
  background: transparent;
  color: var(--text-1);
  font-size: 11.8px;
  outline: none;
}
.search input::-webkit-search-cancel-button {
  display: none;
}
.body {
  flex: 1;
  min-height: 0;
  overflow-y: auto;
  padding: 0 24px 24px;
}
/* Selection is a mode, so it gets its own strip above the list instead of
   living in a menu: the actions have to be one click away when a batch of a
   thousand rows is selected. */
.bulk {
  display: flex;
  align-items: center;
  gap: 4px;
  flex-wrap: wrap;
  margin: 0 24px 10px;
  padding: 6px 8px 6px 12px;
  border-radius: var(--radius-md);
  background: var(--bg-sunken);
  box-shadow: inset 0 0 0 1px var(--line);
}
.bulk-count {
  margin-right: 6px;
  font-size: 11.5px;
  font-weight: 560;
  color: var(--text-2);
}
.bulk-btn {
  height: 26px;
  padding: 0 10px;
  font-size: 11.5px;
}
.pick {
  display: inline-flex;
  align-items: center;
  gap: 6px;
  flex: none;
  cursor: pointer;
}
.pick input {
  width: 13px;
  height: 13px;
  accent-color: var(--fill);
  cursor: pointer;
}
.pick--all {
  margin-left: auto;
  font-size: 11.5px;
  color: var(--text-3);
}
.state {
  display: grid;
  place-items: center;
  min-height: 60%;
}
.tasks {
  display: flex;
  flex-direction: column;
  gap: 8px;
}
/* Dense layout: same information, roughly half the height per row. */
.tasks--compact {
  gap: 2px;
}
.tasks--compact .task {
  gap: 10px;
  padding: 5px 10px 5px 12px;
  border-radius: var(--radius-sm);
}
.tasks--compact .task-glyph {
  width: 20px;
  height: 20px;
  border-radius: 6px;
  box-shadow: none;
  background: transparent;
}
.tasks--compact .task-main {
  flex-direction: row;
  align-items: center;
  gap: 10px;
}
.tasks--compact .task-line {
  flex: 1 1 42%;
  min-width: 0;
  gap: 8px;
}
.tasks--compact .task-bar {
  flex: 1 1 22%;
  margin: 0;
}
.tasks--compact .task-meta {
  flex: 0 0 auto;
  gap: 4px;
  font-size: 11px;
}
.tasks--compact .task-name {
  font-size: 12.2px;
}
.task-state--retry {
  color: var(--text-2);
  text-transform: none;
  letter-spacing: 0;
  font-weight: 500;
}
.task {
  display: flex;
  flex-wrap: wrap;
  align-items: center;
  gap: 13px;
  padding: 12px 12px 12px 14px;
  border-radius: var(--radius-md);
  border: 1px solid var(--line);
  background: var(--bg);
  transition: border-color var(--dur-2) var(--ease-out),
    background-color var(--dur-2) var(--ease-out);
}
.task:hover {
  border-color: var(--line-strong);
}
.task-glyph {
  display: grid;
  place-items: center;
  width: 32px;
  height: 32px;
  flex: none;
  border-radius: 10px;
  color: var(--text-2);
  background: var(--bg-sunken);
  box-shadow: inset 0 0 0 1px var(--line);
}
.task-main {
  flex: 1;
  min-width: 0;
  display: flex;
  flex-direction: column;
  gap: 6px;
}
.task-line {
  display: flex;
  align-items: baseline;
  gap: 10px;
}
.task-name {
  flex: 1;
  font-size: 12.8px;
  font-weight: 500;
}
.task-state {
  flex: none;
  font-size: 10.5px;
  font-weight: 560;
  letter-spacing: 0.03em;
  text-transform: uppercase;
  color: var(--text-3);
}
.task-kind {
  flex: none;
  height: 16px;
  padding: 0 6px;
  border-radius: 999px;
  font-size: 10px;
  line-height: 16px;
  color: var(--text-3);
  box-shadow: inset 0 0 0 1px var(--line);
}
.task-bar {
  position: relative;
  height: 3px;
  border-radius: 999px;
  background: var(--bg-active);
  overflow: hidden;
}
.task-bar-fill {
  height: 100%;
  border-radius: inherit;
  background: var(--fill);
  /* Width is animated by motion-v (`barTransition`). */
}
/* Reading the file (hashing) is a separate stage: the bar refills from 0 once
   bytes really go up, so the dimmer fill makes that restart read as a new phase
   instead of a glitch. */
.task-bar-fill--prep {
  opacity: 0.55;
}
.task-meta {
  display: flex;
  align-items: center;
  gap: 6px;
  font-size: 10.8px;
  color: var(--text-3);
  min-width: 0;
}
.task-error {
  color: var(--text-2);
}
.task-speed {
  font-variant-numeric: tabular-nums;
}
.task-speed--down {
  color: var(--text-3);
}
.task-speed--up {
  color: var(--up);
}
.task-pool {
  display: inline-flex;
  align-items: center;
  gap: 3px;
  color: var(--text-2);
  white-space: nowrap;
}
.dot {
  opacity: 0.55;
}
.task-actions {
  display: flex;
  align-items: center;
  gap: 2px;
  flex: none;
}
.task-badge {
  flex: none;
  width: 14px;
  height: 14px;
  object-fit: contain;
  opacity: 0.9;
}
.task--done .task-state {
  color: var(--text-2);
}
.task--failed .task-bar-fill {
  background: var(--text-3);
}
/* Paused keeps its progress visible but muted, so it reads as "waiting",
   not as "broken". */
.task--paused .task-bar-fill {
  background: var(--text-3);
}
.task--paused .task-state {
  color: var(--text-2);
}

:where(.task) {
  /* `motion.article` — see src/lib/motion.ts. */
  transform: translateY(0);
}

/* The detail panel drops to its own line under the row: it is a sibling of the
   row's flex items, so it takes a full basis and wraps. */
.kids {
  /* `flex-basis: 100%` plus a left margin pushed the panel past the row's
     padding box and the list clipped it. Basis plus `min-width: 0` keeps it
     inside, and a tall set of files scrolls instead of growing the row. */
  flex: 0 0 100%;
  min-width: 0;
  box-sizing: border-box;
  margin: 2px 0 2px 0;
  padding: 4px 0 6px 30px;
  border-left: 1px solid var(--line);
  display: flex;
  flex-direction: column;
  gap: 5px;
  max-height: 240px;
  overflow-y: auto;
  overflow-x: hidden;
}
.kids-empty {
  margin: 0;
  color: var(--text-3);
  font-size: 11.8px;
}
.kid {
  display: flex;
  flex-direction: column;
  min-width: 0;
  gap: 4px;
  padding: 3px 0;
  font-size: 11.8px;
  color: var(--text-2);
}
.kid-head {
  display: flex;
  align-items: center;
  justify-content: space-between;
  gap: 12px;
}
.kid-name {
  min-width: 0;
}
.kid-bar {
  height: 3px;
  border-radius: 999px;
  background: var(--bg-3);
  overflow: hidden;
}
.kid-bar-fill {
  height: 100%;
  border-radius: inherit;
  background: var(--fill);
  transition: width 0.24s linear;
}
.kid-size {
  text-align: right;
  color: var(--text-3);
  font-size: 11px;
  white-space: nowrap;
}
.kid-state {
  flex: none;
  color: var(--text-3);
  font-size: 11px;
  white-space: nowrap;
}
.kids-summary {
  margin: 0 0 2px;
  color: var(--text-3);
  font-size: 11.4px;
}
.kid--bad .kid-name {
  color: var(--text);
}
.kid-act {
  flex: none;
  display: inline-grid;
  place-items: center;
  width: 20px;
  height: 20px;
  padding: 0;
  border: 1px solid var(--line);
  border-radius: 999px;
  background: transparent;
  color: var(--text-2);
  cursor: pointer;
  transition: color 0.16s ease, border-color 0.16s ease;
}
.kid-act:hover {
  color: var(--text);
  border-color: var(--text-3);
}
.kid-act--retry {
  color: var(--text-2);
}
.kid-error {
  margin: 0;
  padding-left: 2px;
  color: var(--text-3);
  font-size: 11px;
  line-height: 1.5;
  word-break: break-all;
}

.rm-text {
  margin: 0 0 6px;
  font-size: 13px;
  color: var(--text-2);
}
.rm-path {
  margin: 0 0 10px;
  padding: 7px 9px;
  border-radius: 8px;
  background: var(--bg-3);
  font-size: 11.5px;
  color: var(--text-2);
  word-break: break-all;
}
.rm-hint {
  margin: 0 0 12px;
  font-size: 12px;
  color: var(--text-3);
  line-height: 1.55;
}
.rm-remember {
  display: flex;
  align-items: center;
  gap: 7px;
  font-size: 12.2px;
  color: var(--text-2);
}
</style>
