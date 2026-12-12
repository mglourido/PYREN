/**
 * An animation clock that runs only while `active()` is true.
 *
 * Call it during component initialisation. Each frame `draw` gets the
 * seconds since the clock last started. When `active()` turns false, or the
 * component goes away, no further frame is asked for: a loop that keeps
 * calling `requestAnimationFrame` with nothing to draw still wakes the
 * webview sixty times a second.
 *
 * It lives in its own module because the lighting page has a variable named
 * `effect`, and Svelte then reads `$effect` there as a store subscription
 * rather than as the rune.
 */
export function previewClock(active: () => boolean, draw: (seconds: number) => void) {
  $effect(() => {
    if (!active()) return;
    const began = performance.now();
    let raf = requestAnimationFrame(function tick(now) {
      draw((now - began) / 1000);
      raf = requestAnimationFrame(tick);
    });
    return () => cancelAnimationFrame(raf);
  });
}
