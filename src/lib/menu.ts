// Keyboard behavior of a popup menu (WAI-ARIA menu pattern, simplified):
// focus the first item when it opens, Up/Down/Home/End move between items,
// Esc (or Tab) closes it and gives the focus back to its button.

export function menu(node: HTMLElement, opts: { close: () => void; trigger?: HTMLElement | null }) {
  let o = opts;
  const items = () =>
    [...node.querySelectorAll<HTMLElement>('[role="menuitem"]')].filter(
      (el) => !(el as HTMLButtonElement).disabled,
    );
  queueMicrotask(() => items()[0]?.focus());

  function closeAndReturn() {
    const t = o.trigger;
    o.close();
    t?.focus();
  }

  function onkey(e: KeyboardEvent) {
    const list = items();
    const i = list.indexOf(document.activeElement as HTMLElement);
    let next = -1;
    switch (e.key) {
      case "ArrowDown":
        next = (i + 1) % list.length;
        break;
      case "ArrowUp":
        next = (i - 1 + list.length) % list.length;
        break;
      case "Home":
        next = 0;
        break;
      case "End":
        next = list.length - 1;
        break;
      case "Escape":
        e.preventDefault();
        e.stopPropagation();
        closeAndReturn();
        return;
      case "Tab":
        o.close();
        return;
      default:
        return;
    }
    e.preventDefault();
    list[next]?.focus();
  }

  node.addEventListener("keydown", onkey);
  return {
    update(n: typeof opts) {
      o = n;
    },
    destroy() {
      node.removeEventListener("keydown", onkey);
    },
  };
}
