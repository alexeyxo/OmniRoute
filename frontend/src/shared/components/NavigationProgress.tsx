"use client";

import { useEffect, useState } from "react";
import { navigationEvent } from "@/shared/utils/dashboardNavigation";

export default function NavigationProgress() {
  const [progress, setProgress] = useState(0);
  useEffect(() => {
    let timer: number;
    let tick: number;
    function stop() {
      window.clearTimeout(timer);
      window.clearInterval(tick);
    }
    function update(event: Event) {
      stop();
      if ((event as CustomEvent<boolean>).detail) {
        // Fast transitions should not flash a progress bar.
        timer = window.setTimeout(() => {
          setProgress(8);
          tick = window.setInterval(
            () => setProgress((p) => Math.min(88, p + (100 - p) * 0.15)),
            150,
          );
        }, 150);
      } else {
        setProgress((p) => (p ? 100 : 0));
        timer = window.setTimeout(() => setProgress(0), 240);
      }
    }
    window.addEventListener(navigationEvent, update);
    return () => {
      stop();
      window.removeEventListener(navigationEvent, update);
    };
  }, []);

  if (progress === 0) return null;

  return (
    <div className="pointer-events-none fixed inset-x-0 top-0 z-[9999] h-0.5" aria-hidden="true">
      {/* Bar and glow are the kit accent (Classic lime, Editions copper), never a literal. */}
      <div
        className="h-full origin-left bg-primary shadow-[0_0_8px_color-mix(in_srgb,var(--color-primary)_60%,transparent)] transition-[width,opacity] duration-200 ease-out"
        style={{
          width: `${progress}%`,
          opacity: progress >= 100 ? 0 : 1,
        }}
      />
    </div>
  );
}
