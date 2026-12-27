// The keyboard can pan the visual viewport without resizing the layout viewport.
export function trackMobileViewport() {
  const viewport = window.visualViewport;
  if (!viewport) return;
  const style = document.documentElement.style;
  function clear() {
    style.removeProperty("--visible-height");
    style.removeProperty("--visible-top");
  }
  function update() {
    if (viewport.scale !== 1) return clear();
    style.setProperty("--visible-height", viewport.height + "px");
    style.setProperty("--visible-top", viewport.offsetTop + "px");
  }
  update();
  viewport.addEventListener("resize", update);
  viewport.addEventListener("scroll", update);
  return () => {
    viewport.removeEventListener("resize", update);
    viewport.removeEventListener("scroll", update);
    clear();
  };
}
