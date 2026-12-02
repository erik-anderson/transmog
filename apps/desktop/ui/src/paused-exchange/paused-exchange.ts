import { attr, observable } from "@microsoft/webui-framework";
import { invoke } from "@tauri-apps/api/core";
import "../header-editor/header-editor.js";
import "../paused-body-editor/paused-body-editor.js";
import "../query-editor/query-editor.js";
import type {
  HeaderConstraint,
  HeaderDraft,
  HeaderEditor,
} from "../header-editor/header-editor.js";
import { boundedCopy, CopyError } from "../inspection-copy.js";
import type {
  AutomationStatus,
  BreakpointCorrelation,
  PausedExchange,
  ResponseAsset,
} from "../models.js";
import type { BreakpointBodyDraft } from "../paused-body-editor/body-draft.js";
import type { PausedBodyEditor } from "../paused-body-editor/paused-body-editor.js";
import type { QueryChangeDetail } from "../query-editor/query-editor.js";
import { captureFocus } from "../rendering.js";
import { describeError } from "../utilities.js";
import { WorkspaceElement } from "../workspace-element.js";
import { breakpointAddress } from "./address.js";
import {
  draftContentType,
  editedAction,
  localDraftChanged,
  localResponseAction,
  localResponseFromAsset,
  messageChanges,
  validateRequestHost,
  type BreakpointAction,
  type LocalResponseDraft,
  type PausedMessage,
  type PausedMessageDraft,
  type SavedBreakpointResponse,
} from "./draft.js";
import { savedResponseChoices, type PauseSavedResponseChoice } from "./saved-responses.js";

export interface BreakpointEditorChange {
  correlation: BreakpointCorrelation;
  draft: PausedMessageDraft;
  dirty: boolean;
}

export interface BreakpointEditorDecision {
  correlation: BreakpointCorrelation;
  action: BreakpointAction;
}

export class PausedExchangeElement extends WorkspaceElement {
  @attr theme = "system";
  @observable message: PausedMessage | null = null;
  @observable busy = false;
  @observable expired = false;
  @observable pauseDeadline = "";
  @observable pauseOutcome = "";
  @observable pauseDecisionError = "";
  @observable pauseBodyLimit = 4 * 1024 * 1024;
  @observable pausedIdentity = "";
  @observable pausedFullUrl = "";
  @observable pausedUrlCopyStatus = "";
  @observable pausedContext = "";
  @observable pausedDirection = "Request";
  @observable pausedOrigin = "";
  @observable pausedMethod = "";
  @observable pausedPath = "";
  @observable pausedStatus = "";
  @observable pausedHasHead = false;
  @observable pausedHasBody = false;
  @observable pausedCanFollow = false;
  @observable pausedFollow = false;
  @observable pausedChanged = false;
  @observable pausedDirty = false;
  @observable pausedChanges = "";
  @observable pausedHeaders: HeaderDraft | null = null;
  @observable pausedHeaderConstraint: HeaderConstraint | null = null;
  @observable pausedBody: BreakpointBodyDraft | null = null;
  @observable pausedBodyType = "";
  @observable pausedBodyInfo = "";
  @observable pausedLocalOpen = false;
  @observable pausedLocalStatus = "200";
  @observable pausedLocalHeaders: HeaderDraft | null = null;
  @observable pausedLocalBody: BreakpointBodyDraft | null = null;
  @observable pausedLocalBodyType = "";
  @observable pausedValidationError = "";
  @observable pausedPrimaryLabel = "";
  @observable pauseSavedResponsesOpen = false;
  @observable pauseSavedResponsesBusy = false;
  @observable pauseSavedResponses: PauseSavedResponseChoice[] = [];
  @observable pauseSavedResponseReference = "";
  @observable pauseSavedResponseText = "";
  @observable pauseSavedResponseError = "";
  @observable pauseSavedResponseCanLoad = false;
  @observable pauseLocalDirty = false;
  pausedHeading!: HTMLHeadingElement;
  pausedOutcome!: HTMLParagraphElement;
  pausedUrlButton?: HTMLButtonElement;
  pausedUrlPopover?: HTMLElement;
  pausedUrlField?: HTMLTextAreaElement;
  pausedMethodInput?: HTMLInputElement;
  pausedStatusInput?: HTMLInputElement;
  pausedLocalStatusInput?: HTMLInputElement;
  pausedContinueButton?: HTMLButtonElement;
  pausedAbortButton?: HTMLButtonElement;
  pausedBodyEditor?: PausedBodyEditor;
  pausedHeadersEditor?: HeaderEditor;
  pausedLocalHeadersEditor?: HeaderEditor;
  pausedLocalButton?: HTMLButtonElement;
  private draft: PausedMessageDraft | null = null;
  private savedResponsesGeneration = 0;
  private pausedUrlPresentation = 0;
  private restorePausedUrlFocus: (() => boolean) | null = null;
  private cancelMountVisibilityWait: (() => void) | null = null;

  messageChanged(): void {
    this.closeFullUrl();
    const message = this.message;
    if (!message) {
      return;
    }
    const { detail } = message;
    this.pausedLocalOpen = false;
    this.closeSavedResponses();
    this.pausedValidationError = "";
    const address = breakpointAddress(detail);
    this.pausedIdentity = address.label;
    this.pausedFullUrl = address.url;
    this.pausedOrigin = address.destination;
    this.pausedDirection = detail.phase.startsWith("request") ? "Request" : "Response";
    const { requestHead } = detail;
    this.pausedHeaderConstraint =
      this.pausedDirection === "Request" && requestHead
        ? (fields) => validateRequestHost(fields, requestHead)
        : null;
    const phase = detail.phase.endsWith("-message")
      ? "headers and body"
      : detail.phase.endsWith("-head")
        ? "headers"
        : "body";
    this.pausedContext = [
      this.pausedDirection + " " + phase,
      detail.status,
      detail.caller ?? "Caller unknown",
    ]
      .filter(Boolean)
      .join(" · ");
    this.pausedHasHead =
      this.pausedDirection === "Request"
        ? Boolean(detail.requestHead)
        : Boolean(detail.responseHead);
    this.pausedHasBody = detail.bodyHex !== null;
    this.pausedCanFollow = detail.phase === "request-head" || detail.phase === "request-message";
    this.pausedBodyInfo = this.bodyInfo(detail);
    this.loadDraft(message.draft);
  }

  expiredChanged(): void {
    if (this.expired && this.pauseSavedResponsesBusy) {
      this.savedResponsesGeneration++;
      this.finishSavedResponseRead();
    }
  }

  closeFullUrl(): void {
    if (this.pausedUrlPopover?.matches(":popover-open")) {
      this.pausedUrlPopover.hidePopover();
    }
    this.restorePausedUrlFocus = null;
  }

  urlPopoverChanging(event: ToggleEvent): void {
    this.pausedUrlPresentation++;
    this.pausedUrlCopyStatus = "";
    if (event.newState === "open" && this.pausedUrlField) {
      this.pausedUrlField.setSelectionRange(0, 0);
      this.pausedUrlField.scrollTo(0, 0);
    }
    const active = this.shadowRoot?.activeElement ?? null;
    this.restorePausedUrlFocus =
      event.newState === "closed" && this.pausedUrlPopover?.contains(active)
        ? captureFocus(this)
        : null;
  }

  urlPopoverToggled(event: ToggleEvent): void {
    if (event.newState !== "closed") {
      return;
    }
    const restore = this.restorePausedUrlFocus;
    this.restorePausedUrlFocus = null;
    if (restore?.() && this.pausedUrlButton?.getClientRects().length) {
      this.pausedUrlButton.focus({ preventScroll: true });
    }
  }

  async copyFullUrl(): Promise<void> {
    const message = this.message;
    const presentation = this.pausedUrlPresentation;
    let status: string;
    try {
      await navigator.clipboard.writeText(boundedCopy(this.pausedFullUrl));
      status = "URL copied.";
    } catch (error: unknown) {
      status = error instanceof CopyError ? error.message : "Select the URL and use Copy.";
    }
    if (
      this.isConnected &&
      this.message === message &&
      this.pausedUrlPresentation === presentation &&
      this.pausedUrlPopover?.matches(":popover-open")
    ) {
      this.pausedUrlCopyStatus = status;
    }
  }

  private bodyInfo({
    bodySize: size,
    wireBodySize: wireSize,
    bodyEncodings: encodings,
    contentType,
  }: PausedExchange): string {
    const sizeText =
      size === null ? "" : `${size.toLocaleString()} ${size === 1 ? "byte" : "bytes"}`;
    const type = contentType || "No content type";
    if (!encodings.length) {
      return [type, sizeText].filter(Boolean).join(" · ");
    }
    const wire = wireSize === null ? "" : ` · ${wireSize.toLocaleString()} wire bytes`;
    return `${type} · ${sizeText} decoded · ${encodings.join(", ")} on wire${wire}`;
  }

  private loadDraft(draft: PausedMessageDraft): void {
    this.draft = draft;
    this.pausedMethod = draft.method;
    this.pausedPath = draft.path;
    this.pausedStatus = draft.status;
    this.pausedFollow = draft.pauseResponse;
    this.pausedHeaders = { ...draft.headers };
    this.pausedBody = draft.body ? { ...draft.body } : null;
    this.pausedBodyType = this.pausedHasHead
      ? draftContentType(draft.headers)
      : (this.message?.detail.contentType ?? "");
    this.loadLocalDraft(draft.local);
    if (this.pausedMethodInput) {
      this.pausedMethodInput.value = draft.method;
    }
    if (this.pausedStatusInput) {
      this.pausedStatusInput.value = draft.status;
    }
    this.updateChanges();
  }

  private loadLocalDraft(local: LocalResponseDraft): void {
    this.pausedLocalStatus = local.status;
    this.pausedLocalHeaders = { ...local.headers };
    this.pausedLocalBody = { ...local.body };
    this.pausedLocalBodyType = draftContentType(local.headers);
    if (this.pausedLocalStatusInput) {
      this.pausedLocalStatusInput.value = local.status;
    }
  }

  private canEdit(): boolean {
    return Boolean(
      this.message &&
      this.draft &&
      !this.busy &&
      !this.expired &&
      Date.now() < this.message.detail.expiresAtUnixMs,
    );
  }

  private updateChanges(): void {
    if (!this.message || !this.draft) {
      return;
    }
    const changes = messageChanges(this.draft, this.message.original, this.pausedBodyType);
    this.pausedChanged = changes.length > 0;
    if (this.draft.pauseResponse) {
      changes.push("pause on response");
    }
    this.pauseLocalDirty = localDraftChanged(this.draft.local, this.message.original.local);
    if (this.pauseLocalDirty) {
      changes.push("local response draft");
    }
    this.pausedDirty = changes.length > 0;
    this.pausedChanges = changes.join(", ");
    this.pausedPrimaryLabel = this.pausedChanged
      ? `Send edited ${this.pausedDirection.toLowerCase()}`
      : this.draft.pauseResponse
        ? "Continue and pause response"
        : "";
  }

  private changeDraft(draft: PausedMessageDraft): boolean {
    if (!this.message || !this.canEdit()) {
      return false;
    }
    this.draft = draft;
    this.pausedValidationError = "";
    this.updateChanges();
    this.$emit("breakpoint-draft-change", {
      correlation: this.message.correlation,
      draft,
      dirty: this.pausedDirty,
    } satisfies BreakpointEditorChange);
    return true;
  }

  input(field: "method" | "path" | "status", event: Event): void {
    if (!this.draft || !this.canEdit()) {
      return;
    }
    const value = (event.currentTarget as HTMLInputElement).value;
    if (field === "method") {
      this.pausedMethod = value;
    }
    if (field === "path") {
      this.pausedPath = value;
    }
    if (field === "status") {
      this.pausedStatus = value;
    }
    this.changeDraft({ ...this.draft, [field]: value });
  }

  queryChanged(event: CustomEvent<QueryChangeDetail>): void {
    if (!this.draft || !this.canEdit()) {
      return;
    }
    this.pausedPath = event.detail.value;
    this.changeDraft({ ...this.draft, path: this.pausedPath });
  }

  headersChanged(local: boolean): void {
    if (!this.draft || !this.canEdit()) {
      return;
    }
    const editor = local ? this.pausedLocalHeadersEditor : this.pausedHeadersEditor;
    if (!editor) {
      return;
    }
    const headers = editor.captureDraft();
    if (local) {
      this.pausedLocalBodyType = draftContentType(headers);
    } else if (this.pausedHasBody) {
      this.pausedBodyType = draftContentType(headers);
    }
    this.changeDraft(
      local
        ? { ...this.draft, local: { ...this.draft.local, headers } }
        : { ...this.draft, headers },
    );
  }

  bodyChanged(local: boolean, event: CustomEvent<BreakpointBodyDraft>): void {
    if (!this.draft || !this.canEdit()) {
      return;
    }
    const body = event.detail;
    this.changeDraft(
      local ? { ...this.draft, local: { ...this.draft.local, body } } : { ...this.draft, body },
    );
  }

  followChanged(event: Event): void {
    if (!this.draft || !this.canEdit()) {
      return;
    }
    this.pausedFollow = (event.currentTarget as HTMLInputElement).checked;
    this.changeDraft({ ...this.draft, pauseResponse: this.pausedFollow });
  }

  localStatusChanged(event: Event): void {
    if (!this.draft || !this.canEdit()) {
      return;
    }
    this.pausedLocalStatus = (event.currentTarget as HTMLInputElement).value;
    this.changeDraft({
      ...this.draft,
      local: { ...this.draft.local, status: this.pausedLocalStatus },
    });
  }

  async toggleLocal(open: boolean): Promise<void> {
    if (!this.draft || (open && !this.canEdit())) {
      return;
    }
    const message = this.message;
    const focus = captureFocus(this);
    this.pausedLocalOpen = open;
    if (!open) {
      this.closeSavedResponses();
    }
    this.pausedValidationError = "";
    this.pausedHeaders = { ...this.draft.headers };
    this.pausedBody = this.draft.body ? { ...this.draft.body } : null;
    this.loadLocalDraft(this.draft.local);
    await this.$whenRendered();
    if (
      !this.isConnected ||
      message !== this.message ||
      this.pausedLocalOpen !== open ||
      !focus()
    ) {
      return;
    }
    (open ? this.pausedLocalStatusInput : this.pausedLocalButton)?.focus();
  }

  closeSavedResponses(): void {
    this.savedResponsesGeneration++;
    this.pauseSavedResponsesOpen = false;
    this.pauseSavedResponsesBusy = false;
    this.pauseSavedResponses = [];
    this.pauseSavedResponseReference = "";
    this.pauseSavedResponseText = "";
    this.pauseSavedResponseError = "";
    this.pauseSavedResponseCanLoad = false;
  }

  private finishSavedResponseRead(): void {
    if (!this.canEdit()) {
      this.pauseSavedResponseText = "";
    }
    this.pauseSavedResponsesBusy = false;
  }

  toggleSavedResponses(): void {
    if (this.pauseSavedResponsesOpen) {
      this.closeSavedResponses();
    } else {
      void this.readSavedResponses();
    }
  }

  async readSavedResponses(): Promise<void> {
    if (!this.canEdit() || !this.pausedLocalOpen || this.pauseSavedResponsesBusy) {
      return;
    }
    const generation = ++this.savedResponsesGeneration;
    const current = (): boolean =>
      this.isConnected && generation === this.savedResponsesGeneration && this.pausedLocalOpen;
    this.pauseSavedResponsesOpen = true;
    this.pauseSavedResponsesBusy = true;
    this.pauseSavedResponseText = "Loading saved responses…";
    this.pauseSavedResponseError = "";
    try {
      const [assets, automation] = await Promise.all([
        invoke<ResponseAsset[]>("response_assets"),
        invoke<AutomationStatus>("automation_status"),
      ]);
      if (current() && this.canEdit()) {
        this.pauseSavedResponses = savedResponseChoices(assets, automation, this.pauseBodyLimit);
        this.pauseSavedResponseText = this.pauseSavedResponses.length
          ? "Load a copy into this draft. Review it before sending."
          : "There are no saved responses in this workspace.";
      }
    } catch (error: unknown) {
      if (current() && this.canEdit()) {
        this.pauseSavedResponseText = "";
        this.pauseSavedResponseError = "Could not list saved responses. " + describeError(error);
      }
    } finally {
      if (current()) {
        this.finishSavedResponseRead();
      }
    }
  }

  chooseSavedResponse(event: Event): void {
    this.pauseSavedResponseReference = (event.currentTarget as HTMLSelectElement).value;
    this.pauseSavedResponseCanLoad = this.pauseSavedResponses.some(
      (choice) => choice.reference === this.pauseSavedResponseReference && !choice.unavailable,
    );
    this.pauseSavedResponseError = "";
  }

  async loadSavedResponse(): Promise<void> {
    if (!this.canEdit() || !this.message || !this.draft || this.pauseSavedResponsesBusy) {
      return;
    }
    const choice = this.pauseSavedResponses.find(
      (item) => item.reference === this.pauseSavedResponseReference && !item.unavailable,
    );
    if (!choice) {
      return;
    }
    const { correlation } = this.message;
    const previous = this.draft.local;
    const generation = ++this.savedResponsesGeneration;
    const current = (): boolean =>
      this.isConnected && generation === this.savedResponsesGeneration && this.pausedLocalOpen;
    this.pauseSavedResponsesBusy = true;
    this.pauseSavedResponseText = "Loading the selected response…";
    this.pauseSavedResponseError = "";
    try {
      const asset = await invoke<SavedBreakpointResponse>("breakpoint_saved_response", {
        correlation,
        reference: choice.reference,
      });
      if (!current() || !this.canEdit() || !this.draft) {
        return;
      }
      if (this.draft.local !== previous) {
        throw new Error(
          "Your local draft changed while the response loaded. Load it again to replace those edits.",
        );
      }
      const local = localResponseFromAsset(asset, this.pauseBodyLimit);
      if (this.changeDraft({ ...this.draft, local })) {
        this.loadLocalDraft(local);
        this.pauseSavedResponseText = `Loaded ${choice.label}. Review the response before sending.`;
      }
    } catch (error: unknown) {
      if (current() && this.canEdit()) {
        this.pauseSavedResponseText = "";
        this.pauseSavedResponseError = describeError(error);
      }
    } finally {
      if (current()) {
        this.finishSavedResponseRead();
      }
    }
  }

  resetDraft(): void {
    if (!this.message || !this.canEdit()) {
      return;
    }
    this.loadDraft(this.message.original);
    this.changeDraft(this.message.original);
  }

  focusEditor(): void {
    if (this.expired) {
      this.focusOutcome(true);
    } else if (this.pausedMethodInput?.getClientRects().length) {
      this.pausedMethodInput.focus();
    } else if (this.pausedStatusInput?.getClientRects().length) {
      this.pausedStatusInput.focus();
    } else if (this.pausedBodyEditor) {
      this.pausedBodyEditor.focusEditor();
    } else {
      this.pausedHeading?.focus();
    }
  }

  focusOutcome(expiredAction = false): void {
    if (this.pausedBodyEditor?.breakpointExpanded) {
      if (expiredAction) {
        this.pausedBodyEditor.focusOutcome();
      }
      return;
    }
    (expiredAction ? this.pausedOutcome : this.pausedHeading)?.focus();
  }

  focusOriginalDecision(kind: "continue" | "abort"): void {
    const button = kind === "continue" ? this.pausedContinueButton : this.pausedAbortButton;
    if (button?.getClientRects().length && !button.disabled) {
      button.focus();
    }
  }

  waitForEditorVisibility(): Promise<boolean> {
    const bodySurface =
      !this.expired &&
      !this.pausedMethodInput?.getClientRects().length &&
      !this.pausedStatusInput?.getClientRects().length
        ? this.pausedBodyEditor?.bodySurface
        : undefined;
    return this.waitForVisibility(bodySurface, true);
  }

  waitForMountVisibility(): Promise<boolean> {
    return this.waitForVisibility();
  }

  private waitForVisibility(bodySurface?: HTMLElement, editorEntry = false): Promise<boolean> {
    this.cancelMountVisibilityWait?.();
    const visible = (): boolean => {
      if (getComputedStyle(this).visibility !== "visible") {
        return false;
      }
      if (editorEntry && this.expired) {
        return Boolean(this.pausedOutcome?.getClientRects().length);
      }
      return !bodySurface || getComputedStyle(bodySurface).visibility === "visible";
    };
    if (visible()) {
      return Promise.resolve(true);
    }
    return new Promise((resolve) => {
      // The mounted Shadow DOM can stay hidden while its component stylesheet loads.
      const observer = new MutationObserver(() => {
        if (visible()) {
          finish(true);
        } else if (bodySurface && !bodySurface.isConnected && !this.expired) {
          finish(false);
        }
      });
      const finish = (ready: boolean): void => {
        observer.disconnect();
        this.cancelMountVisibilityWait = null;
        resolve(ready);
      };
      this.cancelMountVisibilityWait = () => finish(false);
      observer.observe(this, { attributeFilter: ["style"] });
      if (this.shadowRoot) {
        observer.observe(
          this.shadowRoot,
          editorEntry
            ? { childList: true, subtree: true, attributeFilter: ["hidden"] }
            : { childList: true },
        );
      }
      if (bodySurface) {
        observer.observe(bodySurface, { attributeFilter: ["style"] });
        if (bodySurface.shadowRoot) {
          observer.observe(bodySurface.shadowRoot, { childList: true });
        }
      }
    });
  }

  connectedCallback(): void {
    super.connectedCallback();
    // The body editor and header textareas both have their own Enter commands.
    this.addEventListener("keydown", this.sendShortcut, true);
  }

  disconnectedCallback(): void {
    this.cancelMountVisibilityWait?.();
    this.removeEventListener("keydown", this.sendShortcut, true);
    super.disconnectedCallback();
  }

  private readonly sendShortcut = (event: KeyboardEvent): void => {
    if (
      event.key !== "Enter" ||
      !event.ctrlKey ||
      event.shiftKey ||
      event.altKey ||
      event.metaKey ||
      event.isComposing ||
      event.defaultPrevented
    ) {
      return;
    }
    const path = event.composedPath();
    const target = path[0];
    if (!(target instanceof HTMLElement)) {
      return;
    }
    const canSendFromTarget = target.closest(".monaco-editor")
      ? this.pausedBodyEditor?.hasTextFocus()
      : target.matches(':read-write, button[aria-keyshortcuts="Control+Enter"]');
    if (
      !canSendFromTarget ||
      path.some((node) => node instanceof HTMLElement && node.matches(":popover-open")) ||
      !this.canEdit() ||
      this.pauseSavedResponsesBusy ||
      (!this.pausedLocalOpen && !this.pausedPrimaryLabel)
    ) {
      return;
    }
    event.preventDefault();
    event.stopPropagation();
    if (!event.repeat) {
      this.decide(this.pausedLocalOpen ? "local" : "edited");
    }
  };

  bodyDecision(event: CustomEvent<"continue" | "edited" | "abort" | "local">): void {
    this.decide(event.detail);
  }

  decide(kind: "continue" | "edited" | "abort" | "local"): void {
    if (!this.message || !this.draft || !this.canEdit()) {
      return;
    }
    try {
      let action: BreakpointAction;
      if (kind === "edited") {
        action = editedAction({ ...this.message, draft: this.draft }, this.pauseBodyLimit);
      } else if (kind === "local") {
        action = localResponseAction(
          this.draft.local,
          this.message.detail.method,
          this.pauseBodyLimit,
        );
      } else if (kind === "abort") {
        action = { action: "abort", reason: "aborted by Transmog operator" };
      } else {
        action = { action: "continue" };
      }
      this.pausedValidationError = "";
      this.$emit("breakpoint-decision", {
        correlation: this.message.correlation,
        action,
      } satisfies BreakpointEditorDecision);
    } catch (error: unknown) {
      this.pausedValidationError = describeError(error);
    }
  }
}

PausedExchangeElement.define("paused-exchange");
