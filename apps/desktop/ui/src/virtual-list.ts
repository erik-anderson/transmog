// WebView maps have a smaller maximum capacity than arrays. Keep the lookup
// in row ranges so a valid ordering never needs to fit in one Map.
class RowIndexes {
  private readonly ranges: Map<string, number>[] = [];
  set(id: string, index: number): void {
    const range = Math.floor(index / 1_000_000);
    (this.ranges[range] ??= new Map()).set(id, index);
  }
  get(id: string): number | undefined {
    for (const range of this.ranges) {
      const index = range.get(id);
      if (index !== undefined) {
        return index;
      }
    }
    return undefined;
  }
  has(id: string): boolean {
    return this.get(id) !== undefined;
  }
}

/** Maps the height of a virtual document to its browser scrollbar. */
export class ScrollRange {
  private readonly total: number;
  constructor(total: number) {
    this.total = total;
  }
  // Keep the DOM within Chromium's layout range, including at high zoom.
  // Only scroll travel is compressed. Rows and keyboard steps keep their size.
  get scrollHeight(): number {
    return Math.min(this.total, 8_000_000);
  }
  private mapOffset(offset: number, from: number, to: number): number {
    // Map the entire document so resizing a paused viewport cannot change
    // its first visible row. Leave room for a full viewport plus overscan
    // at each end, where mounted rows must fit without negative spacers.
    const edge = 65_536;
    if (from === to || offset <= edge) {
      return offset;
    }
    if (from - offset <= edge) {
      return to - (from - offset);
    }
    return edge + ((offset - edge) * (to - 2 * edge)) / (from - 2 * edge);
  }
  contentOffset(scrollTop: number): number {
    return this.mapOffset(scrollTop, this.scrollHeight, this.total);
  }
  scrollOffset(offset: number): number {
    return this.mapOffset(offset, this.total, this.scrollHeight);
  }
  reveal(top: number, bottom: number, scrollTop: number, height: number): number {
    const offset = this.contentOffset(scrollTop);
    if (top >= offset && bottom <= offset + height) {
      return scrollTop;
    }
    // Center offscreen targets when rounding one physical pixel can skip rows.
    if (this.scrollHeight < this.total) {
      return this.scrollOffset(Math.max(0, (top + bottom - height) / 2));
    }
    return top < offset ? top : Math.max(0, bottom - height);
  }
  spacers(before: number, end: number, scrollTop: number) {
    const available = Math.max(0, this.scrollHeight - (end - before));
    const skipped = this.contentOffset(scrollTop) - scrollTop;
    const top = Math.max(0, Math.min(available, before - skipped));
    return { top, bottom: available - top };
  }
}

/** Uniform row geometry. DOM lifetime never determines identity or selection. */
export class VirtualList {
  ids: string[] = [];
  indexes = new RowIndexes();
  private rowSize = 32;

  reset(ids: string[]): void {
    const previous = this.ids;
    this.ids = ids;
    // Live views often keep the same order or append requests at the end.
    if (ids.length >= previous.length && previous.every((id, index) => ids[index] === id)) {
      // Share the decoded IDs with the existing index instead of retaining both copies.
      for (let index = 0; index < previous.length; index++) {
        ids[index] = previous[index]!;
      }
      for (let index = previous.length; index < ids.length; index++) {
        this.indexes.set(ids[index]!, index);
      }
      return;
    }
    const indexes = new RowIndexes();
    for (let index = 0; index < ids.length; index++) {
      indexes.set(ids[index]!, index);
    }
    this.indexes = indexes;
  }
  get size(): number {
    return this.rowSize;
  }
  offset(index: number): number {
    return Math.max(0, Math.min(index, this.ids.length)) * this.rowSize;
  }
  get total(): number {
    return this.offset(this.ids.length);
  }
  get scrollRange(): ScrollRange {
    return new ScrollRange(this.total);
  }
  uniformSize(size: number): boolean {
    if (!Number.isFinite(size) || size <= 0 || Math.abs(size - this.rowSize) < 0.001) {
      return false;
    }
    this.rowSize = size;
    return true;
  }
  indexAt(offset: number): number {
    const distance = Math.max(0, offset);
    let index = Math.floor(distance / this.rowSize);
    // Division can round below an exact boundary when the row height is fractional.
    if ((index + 1) * this.rowSize <= distance) {
      index++;
    }
    return Math.min(index, Math.max(0, this.ids.length - 1));
  }
  range(offset: number, height: number, overscan: number): { start: number; end: number } {
    if (!this.ids.length) {
      return { start: 0, end: 0 };
    }
    return {
      start: Math.max(0, this.indexAt(offset) - overscan),
      end: Math.min(this.ids.length, this.indexAt(offset + height) + overscan + 1),
    };
  }
  anchor(offset: number): { id: string; delta: number } | null {
    if (!this.ids.length) {
      return null;
    }
    const index = this.indexAt(offset);
    return { id: this.ids[index]!, delta: offset - this.offset(index) };
  }
  restore(anchor: { id: string; delta: number } | null): number | null {
    if (!anchor) {
      return null;
    }
    const index = this.indexes.get(anchor.id);
    return index === undefined
      ? null
      : this.offset(index) + Math.min(anchor.delta, Math.max(0, this.rowSize - 0.01));
  }
}
