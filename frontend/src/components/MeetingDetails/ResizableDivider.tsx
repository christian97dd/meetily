'use client';

import { RefObject, useCallback, useRef, useState } from 'react';

const KEYBOARD_STEP = 24;

function readStoredHeight(storageKey: string): number | null {
  try {
    const value = Number(localStorage.getItem(storageKey));
    return Number.isFinite(value) && value > 0 ? value : null;
  } catch {
    return null;
  }
}

function storeHeight(storageKey: string, height: number | null) {
  try {
    if (height === null) localStorage.removeItem(storageKey);
    else localStorage.setItem(storageKey, String(height));
  } catch {
    // Without storage the height simply isn't remembered
  }
}

/** A height between `min` and what the container leaves after `reserve` px for the content below. */
export function clampHeight(height: number, min: number, containerHeight: number, reserve: number): number {
  const max = Math.max(min, containerHeight - reserve);
  return Math.round(Math.min(Math.max(height, min), max));
}

/**
 * Height of a block the user can drag to resize, remembered across meetings. `null` means the block's
 * own default height.
 */
export function useResizableHeight({
  storageKey,
  min,
  reserve,
  containerRef,
  blockRef,
}: {
  storageKey: string;
  min: number;
  /** Space kept for the content below the block */
  reserve: number;
  containerRef: RefObject<HTMLElement>;
  blockRef: RefObject<HTMLElement>;
}) {
  const [height, setHeight] = useState<number | null>(() => readStoredHeight(storageKey));
  const latest = useRef<number | null>(height);

  const clamp = useCallback(
    (h: number) => clampHeight(h, min, containerRef.current?.clientHeight ?? Number.POSITIVE_INFINITY, reserve),
    [min, reserve, containerRef],
  );

  const apply = useCallback((h: number | null) => {
    latest.current = h;
    setHeight(h);
  }, []);

  const currentHeight = () => blockRef.current?.getBoundingClientRect().height ?? min;

  const onPointerDown = (event: React.PointerEvent) => {
    event.preventDefault();
    const startY = event.clientY;
    const startHeight = currentHeight();
    const move = (e: PointerEvent) => apply(clamp(startHeight + e.clientY - startY));
    const up = () => {
      window.removeEventListener('pointermove', move);
      window.removeEventListener('pointerup', up);
      document.body.style.cursor = '';
      document.body.style.userSelect = '';
      storeHeight(storageKey, latest.current);
    };
    document.body.style.cursor = 'row-resize';
    document.body.style.userSelect = 'none';
    window.addEventListener('pointermove', move);
    window.addEventListener('pointerup', up);
  };

  const onKeyDown = (event: React.KeyboardEvent) => {
    if (event.key !== 'ArrowUp' && event.key !== 'ArrowDown') return;
    event.preventDefault();
    const next = clamp(currentHeight() + (event.key === 'ArrowDown' ? KEYBOARD_STEP : -KEYBOARD_STEP));
    apply(next);
    storeHeight(storageKey, next);
  };

  const reset = () => {
    apply(null);
    storeHeight(storageKey, null);
  };

  return { height, handleProps: { onPointerDown, onKeyDown, onDoubleClick: reset } };
}

/** The bar between two stacked blocks: drag it, use the arrow keys, or double-click to reset. */
export function ResizableDivider({
  label,
  handleProps,
}: {
  label: string;
  handleProps: ReturnType<typeof useResizableHeight>['handleProps'];
}) {
  return (
    <div
      role="separator"
      aria-orientation="horizontal"
      aria-label={label}
      tabIndex={0}
      title="Drag to resize · double-click to reset"
      className="group relative z-10 -my-1 flex h-3 flex-shrink-0 cursor-row-resize items-center justify-center outline-none"
      {...handleProps}
    >
      <div className="h-px w-full bg-border transition-colors group-hover:bg-blue-500 group-focus-visible:bg-blue-500" />
      <div className="absolute h-1 w-10 rounded-full bg-muted-foreground/40 transition-colors group-hover:bg-blue-500 group-focus-visible:bg-blue-500" />
    </div>
  );
}
