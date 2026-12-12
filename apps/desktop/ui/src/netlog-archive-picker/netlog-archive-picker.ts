import { WebUIElement, observable } from "@microsoft/webui-framework";
import { invoke } from "@tauri-apps/api/core";

export class NetlogArchivePicker extends WebUIElement {
  @observable members: string[] = [];
  @observable page = 1;
  @observable pageCount = 1;
  @observable filename = "";
  @observable selected = "";
  private pages: string[][] = [];
  dialog!: HTMLDialogElement;
  choices!: HTMLFieldSetElement;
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
      const pages: string[][] = [];
      let offset = 0;
      while (true) {
        const [members, more] = await invoke<[string[], boolean]>("netlog_archive_members", {
          operationId,
          offset,
        });
        if (!this.isConnected || !current()) {
          return null;
        }
        if (!members.length) {
          throw new Error("The archive has no readable NetLog files.");
        }
        pages.push(members);
        offset += members.length;
        if (!more) {
          break;
        }
      }
      const member = offset === 1 ? pages[0]![0]! : await this.choose(path, pages, current);
      if (member === null || !current()) {
        return null;
      }
      retried = true;
      return await operation(member, offset > 1);
    } finally {
      if (!retried) {
        void invoke("cancel_trace_import", { operationId }).catch(() => {});
      }
    }
  }

  private async choose(
    path: string,
    pages: string[][],
    current: () => boolean,
  ): Promise<string | null> {
    this.filename = path.split(/[\\/]/).pop() ?? path;
    this.pages = pages;
    this.pageCount = pages.length;
    this.showPage(1);
    await this.$whenRendered();
    if (!this.isConnected || !current()) {
      return null;
    }
    return new Promise((resolve) => {
      this.resolveChoice = resolve;
      this.dialog.showModal();
    });
  }

  previousPage(): void {
    this.showPage(this.page - 1);
  }

  nextPage(): void {
    this.showPage(this.page + 1);
  }

  private showPage(page: number): void {
    const members = this.pages[page - 1];
    if (members) {
      this.page = page;
      this.members = members;
      this.selected = "";
      this.choices.scrollTop = 0;
    }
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
    this.pages = [];
    this.members = [];
    this.selected = "";
    resolve?.(member);
  }

  disconnectedCallback(): void {
    this.cancel();
    super.disconnectedCallback();
  }
}

NetlogArchivePicker.define("netlog-archive-picker");
