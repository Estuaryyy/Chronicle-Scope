import type React from 'react';

/** Horizontal scrolling of the strip that holds the dragged items. */
export interface EdgeScroll {
  box: HTMLElement;
  get(): number;
  by(dx: number): void;
}

/**
 * Drag one item of a horizontal strip to a new place. The item follows the
 * pointer and its neighbours slide out of the way; `mirrors` are parallel
 * strips (the filter cells under the column headers) that move the same way.
 * Nothing happens until the pointer has moved a few pixels, so a plain click
 * still reaches the item. `done(from, to)` must re-render synchronously.
 *
 * With `mark`, the neighbours stay where they are: a line of that height
 * snaps to the gap the item will land in, and the item drops there at once.
 */
export function startReorder(
  e: React.MouseEvent,
  index: number,
  items: HTMLElement[],
  mirrors: HTMLElement[][],
  done: (from: number, to: number) => void,
  edge?: EdgeScroll,
  mark?: { height(): number },
) {
  if (e.button !== 0 || items.length < 2) return;
  const x0 = e.clientX;
  const rects = items.map((el) => el.getBoundingClientRect());
  const mid = rects.map((r) => r.left + r.width / 2);
  const w = rects[index].width;
  const scroll0 = edge?.get() ?? 0;
  const strips = [items, ...mirrors.filter((m) => m.length === items.length)];
  let active = false;
  let target = index;
  let pointer = x0;
  let timer = 0;
  let line: HTMLElement | null = null;

  const place = () => {
    const dx = pointer - x0 + ((edge?.get() ?? 0) - scroll0);
    if (mark) {
      // Gaps between items: before each one, and after the last.
      const moved = (edge?.get() ?? 0) - scroll0;
      const gaps = [...rects.map((r) => r.left), rects[rects.length - 1].right];
      let k = 0;
      for (let j = 1; j < gaps.length; j++) if (Math.abs(gaps[j] - moved - pointer) < Math.abs(gaps[k] - moved - pointer)) k = j;
      target = k > index ? k - 1 : k;
      for (const strip of strips) strip[index].style.transform = `translateX(${dx}px)`;
      if (line) {
        const box = edge?.box.getBoundingClientRect();
        const x = gaps[k] - moved;
        line.style.left = `${Math.round(x) - 1}px`;
        line.style.opacity = target === index || (box && (x < box.left - 1 || x > box.right + 1)) ? '0' : '1';
      }
      return;
    }
    const at = mid[index] + dx;
    target = index;
    while (target < items.length - 1 && at > mid[target + 1]) target++;
    while (target > 0 && at < mid[target - 1]) target--;
    for (const strip of strips)
      strip.forEach((el, j) => {
        const shift = j === index ? dx : j > index && j <= target ? -w : j < index && j >= target ? w : 0;
        el.style.transform = shift ? `translateX(${shift}px)` : '';
      });
  };

  const onMove = (m: MouseEvent) => {
    pointer = m.clientX;
    if (!active) {
      if (Math.abs(pointer - x0) < 5) return;
      active = true;
      document.body.classList.add('reordering');
      for (const strip of strips)
        strip.forEach((el, j) => {
          el.style.transition = j === index || mark ? 'none' : 'transform 170ms cubic-bezier(0.2, 0, 0, 1)';
          if (j === index) el.classList.add('dragging');
        });
      if (mark) {
        line = document.createElement('div');
        line.className = 'dropline';
        line.style.top = `${rects[index].top}px`;
        line.style.height = `${mark.height()}px`;
        document.body.appendChild(line);
      }
      if (edge)
        timer = window.setInterval(() => {
          const r = edge.box.getBoundingClientRect();
          const push = pointer < r.left + 48 ? -14 : pointer > r.right - 48 ? 14 : 0;
          if (push) {
            edge.by(push);
            place();
          }
        }, 16);
    }
    place();
  };

  const onUp = () => {
    window.removeEventListener('mousemove', onMove);
    window.removeEventListener('mouseup', onUp);
    window.clearInterval(timer);
    if (!active) return;
    // The click that ends a drag must not reach the item (it would sort or switch tab).
    const eat = (c: MouseEvent) => {
      c.stopPropagation();
      c.preventDefault();
    };
    window.addEventListener('click', eat, { capture: true, once: true });
    window.setTimeout(() => window.removeEventListener('click', eat, { capture: true }), 60);

    if (mark) {
      line?.remove();
      if (target !== index) done(index, target);
      for (const strip of strips) {
        strip[index].style.transition = '';
        strip[index].style.transform = '';
        strip[index].classList.remove('dragging');
      }
      document.body.classList.remove('reordering');
      return;
    }
    // Glide into the free slot, then hand over to the real re-order.
    let rest = 0;
    if (target > index) for (let j = index + 1; j <= target; j++) rest += rects[j].width;
    else for (let j = target; j < index; j++) rest -= rects[j].width;
    for (const strip of strips) {
      strip[index].style.transition = 'transform 140ms cubic-bezier(0.2, 0, 0, 1)';
      strip[index].style.transform = `translateX(${rest}px)`;
    }
    window.setTimeout(() => {
      if (target !== index) done(index, target);
      for (const strip of strips)
        for (const el of strip) {
          el.style.transition = '';
          el.style.transform = '';
          el.classList.remove('dragging');
        }
      document.body.classList.remove('reordering');
    }, 150);
  };

  window.addEventListener('mousemove', onMove);
  window.addEventListener('mouseup', onUp);
}

/** `list` with the item at `from` moved to position `to`. */
export function moved<T>(list: T[], from: number, to: number): T[] {
  const out = list.slice();
  out.splice(to, 0, ...out.splice(from, 1));
  return out;
}
