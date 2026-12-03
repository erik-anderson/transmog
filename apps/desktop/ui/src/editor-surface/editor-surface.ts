import { WebUIElement, attr, observable } from "@microsoft/webui-framework";
import { activeElement } from "../rendering.js";

/** A roomy embedded editor that can become a modal child-window surface. */
export class EditorSurface extends WebUIElement {
  @attr label = "Editor";
  @observable expanded = false;
  surface!: HTMLDialogElement;
  toggle(): void {
    if (this.expanded) {
      this.restore();
      return;
    }
    this.surface.close();
    this.surface.showModal();
    this.expanded = true;
    this.$emit("editor-expanded");
  }
  cancel(event: Event): void {
    event.preventDefault();
    this.restore();
  }
  closed(): void {
    if (!this.surface.open) {
      this.expanded = false;
      this.surface.show();
    }
  }
  hasModalFocus(): boolean {
    if (!this.expanded) {
      return false;
    }
    // The native top layer can bypass the host's :focus-within state.
    let active: Node | null = activeElement(this.ownerDocument);
    while (active && active !== this.surface) {
      active =
        (active instanceof Element && active.assignedSlot) ||
        (active instanceof ShadowRoot ? active.host : active.parentNode);
    }
    return active === this.surface;
  }
  restore(restoreFocus = true): boolean {
    if (!this.expanded) {
      return false;
    }
    this.surface.close();
    this.surface.show();
    this.expanded = false;
    this.$emit("editor-restored", restoreFocus);
    return true;
  }
}
EditorSurface.define("editor-surface");
