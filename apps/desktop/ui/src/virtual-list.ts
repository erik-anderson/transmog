/** Uniform row geometry. DOM lifetime never determines identity or selection. */
export class VirtualList {
  ids: string[] = [];
  indexes = new Map<string, number>();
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
    const indexes = new Map<string, number>();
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
