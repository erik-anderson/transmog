import { WebUIElement, observable } from "@microsoft/webui-framework";
import { invoke } from "@tauri-apps/api/core";

export class NetlogArchivePicker extends WebUIElement {
  @observable members: string[] = [];
  @observable filename = "";
  @observable selected = "";
  dialog!: HTMLDialogElement;
  private resolveChoice: ((member: string | null) => void) | null = null;

  async run<T>(
    path: string,
    operationId: string,
    operation: (member: string | null, confirmed: boolean) => Promise<T>,
    current: () => boolean,
  ): Promise<T | null> {
    try {
      return await operation(null, false);
    } catch (error: unknown) {
      if (!(
        typeof error === "object" &&
        error !== null &&
        "category" in error &&
        error.category === "archive-member-required"
      )) {
        throw error;
      }
    }
    let retried = false;
    try {
      if (!current()) {
        return null;
      }
      const members = await invoke<string[]>("netlog_archive_members", { operationId });
      if (!this.isConnected || !current()) {
        return null;
      }
      const member = members.length === 1 ? members[0]! : await this.choose(path, members, current);
      if (member === null || !current()) {
        return null;
      }
      retried = true;
      return await operation(member, members.length > 1);
    } finally {
      if (!retried) {
        void invoke("cancel_trace_import", { operationId }).catch(() => {});
      }
    }
  }

  private async choose(
    path: string,
    members: string[],
    current: () => boolean,
  ): Promise<string | null> {
    if (!members.length) {
      throw new Error("The archive has no readable NetLog files.");
    }
    this.filename = path.split(/[\\/]/).pop() ?? path;
    this.members = members;
    this.selected = "";
    await this.$whenRendered();
    if (!this.isConnected || !current()) {
      return null;
    }
    return new Promise((resolve) => {
      this.resolveChoice = resolve;
      this.dialog.showModal();
    });
  }

  select(member: string): void {
    this.selected = member;
  }

  submit(event: SubmitEvent): void {
    event.preventDefault();
    if (this.selected) {
      this.finish(this.selected);
    }
  }

  cancel(event?: Event): void {
    event?.preventDefault();
    this.finish(null);
  }

  private finish(member: string | null): void {
    const resolve = this.resolveChoice;
    this.resolveChoice = null;
    this.dialog?.close();
    resolve?.(member);
  }

  disconnectedCallback(): void {
    this.cancel();
    super.disconnectedCallback();
  }
}

NetlogArchivePicker.define("netlog-archive-picker");
