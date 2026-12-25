/**
 * Smooth pointer-capture split-pane handles (vertical `col-resize` and horizontal `row-resize`).
 * Zero external dependencies, zero `innerHTML`.
 */

export interface SplitterOptions {
  readonly orientation: "vertical" | "horizontal";
  /** Return the current pixel size of the controlled pane. */
  readonly getSize: () => number;
  /** Apply a clamped pixel size to the controlled pane. */
  readonly setSize: (px: number) => void;
  /** Minimum allowed pane size in pixels. */
  readonly minPx: number;
  /** Maximum allowed pane size in pixels (can be dynamic via function). */
  readonly maxPx: number | (() => number);
  /** Default pixel size restored on double-click. */
  readonly defaultPx: number;
  /**
   * Direction multiplier:
   *  `1` means dragging right/down increases the controlled pane (e.g. left sidebar / top pane).
   *  `-1` means dragging left/up increases the controlled pane (e.g. right inspector / bottom pane).
   */
  readonly direction: 1 | -1;
  readonly ariaLabel: string;
}

export function createSplitHandle(opts: SplitterOptions): HTMLDivElement {
  const handle = document.createElement("div");
  handle.className = `split-handle split-handle-${opts.orientation}`;
  handle.setAttribute("role", "separator");
  handle.setAttribute("aria-orientation", opts.orientation);
  handle.setAttribute("aria-label", opts.ariaLabel);
  handle.tabIndex = 0;
  handle.title = "Drag to resize · Double-click to reset";

  const grip = document.createElement("div");
  grip.className = "split-handle-grip";
  handle.appendChild(grip);

  const clamp = (val: number): number => {
    const dynamicMax = typeof opts.maxPx === "function" ? opts.maxPx() : opts.maxPx;
    const safeMax = Math.max(opts.minPx, dynamicMax);
    return Math.round(Math.max(opts.minPx, Math.min(safeMax, val)));
  };

  let activePointerId: number | null = null;
  let startCoord = 0;
  let startSize = 0;
  let usingWindowFallback = false;

  const onMove = (evt: PointerEvent): void => {
    if (activePointerId === null || evt.pointerId !== activePointerId) {
      return;
    }
    const coord = opts.orientation === "vertical" ? evt.clientX : evt.clientY;
    const delta = (coord - startCoord) * opts.direction;
    opts.setSize(clamp(startSize + delta));
  };

  const cleanupDrag = (pointerIdToRelease?: number): void => {
    if (activePointerId === null) {
      return;
    }
    const pid = pointerIdToRelease ?? activePointerId;
    activePointerId = null;
    handle.classList.remove("dragging");
    document.body.classList.remove("resizing-col", "resizing-row");
    window.removeEventListener("blur", onWindowBlur);
    if (usingWindowFallback) {
      usingWindowFallback = false;
      window.removeEventListener("pointermove", onMove);
      window.removeEventListener("pointerup", onEnd);
      window.removeEventListener("pointercancel", onEnd);
    }
    try {
      if (handle.hasPointerCapture(pid)) {
        handle.releasePointerCapture(pid);
      }
    } catch {
      // Ignore release errors.
    }
  };

  const onEnd = (evt: PointerEvent): void => {
    if (activePointerId === null || evt.pointerId !== activePointerId) {
      return;
    }
    cleanupDrag(evt.pointerId);
  };

  const onWindowBlur = (): void => {
    cleanupDrag();
  };

  handle.addEventListener("pointerdown", (evt: PointerEvent) => {
    if (evt.button !== 0 || activePointerId !== null) {
      return;
    }
    evt.preventDefault();
    activePointerId = evt.pointerId;
    startCoord = opts.orientation === "vertical" ? evt.clientX : evt.clientY;
    startSize = opts.getSize();
    handle.classList.add("dragging");
    document.body.classList.add(
      opts.orientation === "vertical" ? "resizing-col" : "resizing-row"
    );
    window.addEventListener("blur", onWindowBlur);
    try {
      handle.setPointerCapture(evt.pointerId);
    } catch {
      usingWindowFallback = true;
      window.addEventListener("pointermove", onMove);
      window.addEventListener("pointerup", onEnd);
      window.addEventListener("pointercancel", onEnd);
    }
  });

  handle.addEventListener("pointermove", onMove);
  handle.addEventListener("pointerup", onEnd);
  handle.addEventListener("pointercancel", onEnd);
  handle.addEventListener("lostpointercapture", onEnd);

  handle.addEventListener("dblclick", () => {
    opts.setSize(clamp(opts.defaultPx));
  });

  // Keyboard accessibility (arrow keys nudge by 16px, Home resets)
  handle.addEventListener("keydown", (evt: KeyboardEvent) => {
    const step = evt.shiftKey ? 40 : 16;
    if (opts.orientation === "vertical") {
      if (evt.key === "ArrowLeft") {
        evt.preventDefault();
        opts.setSize(clamp(opts.getSize() - step * opts.direction));
      } else if (evt.key === "ArrowRight") {
        evt.preventDefault();
        opts.setSize(clamp(opts.getSize() + step * opts.direction));
      } else if (evt.key === "Home") {
        evt.preventDefault();
        opts.setSize(clamp(opts.defaultPx));
      }
    } else {
      if (evt.key === "ArrowUp") {
        evt.preventDefault();
        opts.setSize(clamp(opts.getSize() - step * opts.direction));
      } else if (evt.key === "ArrowDown") {
        evt.preventDefault();
        opts.setSize(clamp(opts.getSize() + step * opts.direction));
      } else if (evt.key === "Home") {
        evt.preventDefault();
        opts.setSize(clamp(opts.defaultPx));
      }
    }
  });

  return handle;
}
