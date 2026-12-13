import { useRef, type TouchEvent } from "react";

// Only a single finger starting on the left edge or at the top can navigate.
export function useGestures(refresh?: () => void, back?: () => void) {
  const start = useRef<{x:number; y:number; top:boolean} | null>(null);
  return {
    onTouchStart(event: TouchEvent<HTMLElement>) {
      const touch = event.touches[0];
      start.current = event.touches.length === 1 && !(event.target as Element).closest("button,input,textarea,a,pre,video,audio")
        ? {x: touch.clientX, y: touch.clientY, top:event.currentTarget.scrollTop <= 0}
        : null;
    },
    onTouchCancel() { start.current = null; },
    onTouchEnd(event: TouchEvent<HTMLElement>) {
      const origin = start.current;
      start.current = null;
      if (!origin || window.getSelection()?.toString()) return;
      const dx = event.changedTouches[0].clientX - origin.x;
      const dy = event.changedTouches[0].clientY - origin.y;
      if (origin.x < 26 && dx > 85 && dx > 2 * Math.abs(dy)) back?.();
      else if (origin.top && dy > 100 && dy > 2 * Math.abs(dx)) refresh?.();
    },
  };
}
