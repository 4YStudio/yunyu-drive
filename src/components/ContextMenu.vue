<script setup lang="ts">
import { nextTick, onBeforeUnmount, ref, watch } from "vue";
import { AnimatePresence, motion } from "motion-v";
import { getCurrentWindow } from "@tauri-apps/api/window";
import { invoke } from "@tauri-apps/api/core";
import Icon from "@/components/Icon.vue";
import { popHidden, popLeaveTransition, popShown, popTransition } from "@/lib/motion";
import { IS_TAURI } from "@/lib/host";
import type { MenuItem } from "@/lib/menu";

const props = defineProps<{
  open: boolean;
  x: number;
  y: number;
  items: MenuItem[];
}>();
const emit = defineEmits<{ select: [string]; close: [] }>();

const root = ref<unknown>(null);
const pos = ref({ x: props.x, y: props.y });
let unlistenWindowFocus: (() => void) | null = null;
let pollTimer: ReturnType<typeof setInterval> | null = null;
let listenersOn = false;
// Diagnostics: last logged state, so the log only records *changes* instead of
// spamming one line every 400 ms. Findable in app.log as `[ctxmenu]`.
let lastDiag = "";
function diag(message: string) {
  if (message === lastDiag) return;
  lastDiag = message;
  if (IS_TAURI) {
    void invoke<void>("log_file", { message: `[ctxmenu] ${message}` }).catch(() => {});
  }
}

/**
 * `motion.div` is a component, so the template `ref` holds the component
 * instance, not the raw element — calling `getBoundingClientRect` on it threw
 * and (because clamp ran *before* listener registration) silently stopped the
 * whole open sequence. Unwrap `.$el`, and never let positioning throw: it must
 * never block the defocus listeners from being attached.
 */
function rootEl(): HTMLElement | null {
  const r = root.value as { getBoundingClientRect?: unknown; $el?: HTMLElement } | null;
  if (!r) return null;
  if (typeof r.getBoundingClientRect === "function") return r as HTMLElement;
  return r.$el ?? null;
}

function clamp() {
  try {
    const el = rootEl();
    if (!el) return;
    const rect = el.getBoundingClientRect();
    if (!rect.width || !rect.height) return;
    const margin = 8;
    let x = props.x;
    let y = props.y;
    if (x + rect.width + margin > window.innerWidth) x = window.innerWidth - rect.width - margin;
    if (y + rect.height + margin > window.innerHeight) y = props.y - rect.height;
    pos.value = { x: Math.max(margin, x), y: Math.max(margin, y) };
  } catch (err) {
    diag(`clamp threw: ${String(err)}`);
  }
}

/** Attaches the global listeners exactly once while the menu is open. */
async function ensureListeners() {
  if (listenersOn) return;
  listenersOn = true;
  diag(`open at ${Math.round(props.x)},${Math.round(props.y)} isTauri=${IS_TAURI}`);
  window.addEventListener("pointerdown", onOutside, true);
  window.addEventListener("keydown", onKey);
  // Close on window/app defocus. Layered because each platform misses some:
  //   - `blur`            works in a plain browser and some Tauri targets,
  //   - `visibilitychange` fires on minimize / virtual-desktop switch,
  //   - `onFocusChanged`  is immediate on Windows and macOS,
  //   - `isFocused()`     polling covers Linux X11,
  //   - `document.hasFocus()` is the only signal that works on Linux
  //     **Wayland** (KDE/GNOME): winit's focus tracking is unsupported /
  //     unreliable there (tauri://blur never fires, isFocused() stays true),
  //     but WebKitGTK reads focus straight from the GTK keyboard state, which
  //     KWin/Mutter update correctly when the window is defocused.
  window.addEventListener("blur", onBlur);
  document.addEventListener("visibilitychange", onVisibility);
  if (IS_TAURI) {
    const win = getCurrentWindow();
    unlistenWindowFocus = await win.onFocusChanged(({ payload: focused }) => {
      diag(`signal: onFocusChanged(${focused}) → ${focused ? "keep" : "close"}`);
      if (!focused) close();
    });
    pollTimer = setInterval(() => {
      void checkFocus();
    }, 400);
  }
}

function detachListeners() {
  if (!listenersOn) return;
  listenersOn = false;
  window.removeEventListener("pointerdown", onOutside, true);
  window.removeEventListener("keydown", onKey);
  window.removeEventListener("blur", onBlur);
  document.removeEventListener("visibilitychange", onVisibility);
  if (unlistenWindowFocus) {
    unlistenWindowFocus();
    unlistenWindowFocus = null;
  }
  if (pollTimer) {
    clearInterval(pollTimer);
    pollTimer = null;
  }
}

// Open/close transitions.
watch(
  () => props.open,
  async (open) => {
    if (!open) {
      detachListeners();
      return;
    }
    lastDiag = "";
    pos.value = { x: props.x, y: props.y };
    await nextTick();
    clamp();
    void ensureListeners();
  },
);

// Reposition when the pointer moves while already open (right-clicking a
// different element): `open` may not change (true → close → true nets to no
// change, so the watcher above never fires), but `x`/`y` do.
watch(
  () => [props.x, props.y] as const,
  async () => {
    if (!props.open) return;
    pos.value = { x: props.x, y: props.y };
    await nextTick();
    clamp();
    // A close→reopen in the same tick can leave listeners detached (the open
    // watcher saw no net change); re-attach so the moved menu still closes.
    void ensureListeners();
  },
);

function onOutside(event: PointerEvent) {
  const el = rootEl();
  if (el && !el.contains(event.target as Node)) close();
}
function onKey(event: KeyboardEvent) {
  if (event.key === "Escape") close();
}
function onBlur() {
  diag("signal: window.blur → close");
  close();
}
function onVisibility() {
  if (document.hidden) {
    diag("signal: visibilitychange(hidden) → close");
    close();
  }
}
async function checkFocus() {
  if (!IS_TAURI) return;
  // `document.hasFocus()` is synchronous and reads the GTK keyboard focus —
  // the one source that is trustworthy on Wayland. Close on it first.
  const docFocused = document.hasFocus();
  if (!docFocused) {
    diag("poll: document.hasFocus()=false → close");
    close();
    return;
  }
  try {
    const focused = await getCurrentWindow().isFocused();
    diag(`poll: doc=${docFocused} native=${focused}`);
    if (!focused) {
      diag("poll: native isFocused()=false → close");
      close();
    }
  } catch (err) {
    diag(`poll: isFocused threw ${String(err)}`);
  }
}
function close() {
  diag("close");
  detachListeners();
  emit("close");
}
onBeforeUnmount(detachListeners);

function pick(item: MenuItem) {
  if (item.disabled) return;
  emit("select", item.id);
  close();
}
</script>

<template>
  <Teleport to="body">
    <AnimatePresence>
      <motion.div
        v-if="open"
        ref="root"
        class="menu"
        :style="{ left: `${pos.x}px`, top: `${pos.y}px` }"
        role="menu"
        :initial="popHidden"
        :animate="popShown"
        :exit="{ ...popHidden, transition: popLeaveTransition }"
        :transition="popTransition"
      >
        <template v-for="item in items" :key="item.id">
          <div v-if="item.separatorBefore" class="menu-sep" />
          <button
            class="menu-item"
            :class="{ 'menu-item--danger': item.danger, 'menu-item--disabled': item.disabled }"
            role="menuitem"
            :disabled="item.disabled"
            @click="pick(item)"
          >
            <Icon v-if="item.icon" :name="item.icon" :size="15" class="menu-icon" />
            <span v-else class="menu-icon" />
            <span class="menu-label">{{ item.label }}</span>
            <span v-if="item.hint" class="menu-hint">{{ item.hint }}</span>
          </button>
        </template>
      </motion.div>
    </AnimatePresence>
  </Teleport>
</template>

<style scoped>
.menu {
  position: fixed;
  z-index: 120;
  min-width: 194px;
  padding: 5px;
  border-radius: var(--radius-md);
  background: color-mix(in srgb, var(--bg) 92%, transparent);
  backdrop-filter: blur(22px) saturate(150%);
  border: 1px solid var(--line);
  box-shadow: var(--shadow-lg);
}
.menu-item {
  display: flex;
  align-items: center;
  gap: 9px;
  width: 100%;
  height: 31px;
  padding: 0 9px;
  border-radius: var(--radius-xs);
  font-size: 12.8px;
  font-weight: 470;
  color: var(--text);
  text-align: left;
  transition: background-color var(--dur-1) var(--ease-out);
}
.menu-item:hover {
  background: var(--bg-hover);
}
.menu-item--danger {
  color: var(--text);
}
.menu-item--danger:hover {
  background: var(--bg-active);
}
.menu-item--disabled {
  opacity: 0.38;
  pointer-events: none;
}
.menu-icon {
  display: inline-flex;
  width: 15px;
  color: var(--text-2);
}
.menu-item--danger .menu-icon {
  color: var(--text);
}
.menu-label {
  flex: 1;
}
.menu-hint {
  font-size: 10.5px;
  color: var(--text-3);
  font-family: var(--font-mono);
}
.menu-sep {
  height: 1px;
  margin: 5px 7px;
  background: var(--line);
}
</style>
