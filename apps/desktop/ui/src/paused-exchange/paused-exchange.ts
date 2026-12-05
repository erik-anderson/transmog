import { attr, observable } from "@microsoft/webui-framework";
import { invoke } from "@tauri-apps/api/core";
import "../breakpoint-draft-review/breakpoint-draft-review.js";
import "../header-editor/header-editor.js";
import "../paused-body-editor/paused-body-editor.js";
import "../query-editor/query-editor.js";
import type { BreakpointDraftReviewInput } from "../breakpoint-draft-review/breakpoint-draft-review.js";
import type {
  HeaderConstraint,
  HeaderDraft,
  HeaderEditor,
} from "../header-editor/header-editor.js";
import { boundedCopy, CopyError } from "../inspection-copy.js";
import {
  breakpointDraftInspection,
  breakpointSentInspection,
  type BreakpointJsonChange,
  type PausedInspectorSource,
  type SubmittedRequestInspection,
} from "../message-inspector/paused-source.js";
import type { MessageSide } from "../message-side-switch/message-side-switch.js";
import type {
  AutomationStatus,
  BreakpointCorrelation,
  BreakpointMatchReason,
  PausedExchange,
  ResponseAsset,
} from "../models.js";
import {
  breakpointBodyHasBytes,
  type BreakpointBodyDraft,
} from "../paused-body-editor/body-draft.js";
import type {
  BreakpointBodyExpansion,
  PausedBodyEditor,
} from "../paused-body-editor/paused-body-editor.js";
import type { QueryChangeDetail } from "../query-editor/query-editor.js";
import { captureFocus, renderPresentation } from "../rendering.js";
import { describeError } from "../utilities.js";
import { WorkspaceElement } from "../workspace-element.js";
import { breakpointAddress } from "./address.js";
import {
  canSendTestResponseBody,
  draftContentType,
  editedAction,
  emptyResponseAtHeaders,
  localDraftChanged,
  localResponseAction,
  localResponseFromAsset,
  messageChanges,
  responseBodyPresentation,
  statusAllowsNewBody,
  unavailableBodyNotice,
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

export interface BreakpointEditRuleDetail {
  correlation: BreakpointCorrelation;
  ruleId: string;
}

export interface ReleasedBreakpointRequest {
  status: string;
  submitted: SubmittedRequestInspection | null;
}

export class PausedExchangeElement extends WorkspaceElement {
  @attr theme = "system";
  @observable message: PausedMessage | null = null;
  @observable submittedRequest: SubmittedRequestInspection | null = null;
  @observable busy = false;
  @observable expired = false;
  @observable releasedRequest: ReleasedBreakpointRequest | null = null;
  @observable followedResponse = false;
  @observable pauseDeadline = "";
  @observable pauseOutcome = "";
  @observable pauseDecisionError = "";
  @observable pauseBodyLimit = 4 * 1024 * 1024;
  @observable pausedIdentity = "";
  @observable pausedFullUrl = "";
  @observable pausedUrlCopyStatus = "";
  @observable pausedContext = "";
  @observable pausedDirection = "Request";
  @observable pausedSide: MessageSide = "request";
  @observable pausedEditSide: MessageSide = "request";
  @observable pausedOtherSide: MessageSide = "response";
  @observable pausedInspect = false;
  @observable pausedInspection: PausedInspectorSource | null = null;
  @observable requestReference: PausedInspectorSource | null = null;
  @observable submittedRequestInspection: PausedInspectorSource | null = null;
  @observable requestReferenceStage = "sent";
  @observable pausedOrigin = "";
  @observable pausedMethod = "";
  @observable pausedPath = "";
  @observable pausedStatus = "";
  @observable pausedHasHead = false;
  @observable pausedHasBody = false;
  @observable pausedBodylessNotice = "";
  @observable pausedBodyRuleChoices: BreakpointMatchReason[] = [];
  @observable pausedBodyEditorHidden = false;
  @observable pausedBodyAction = "";
  private pausedBodyNeedsStatus = false;
  @observable pausedCanFollow = false;
  @observable pausedFollow = false;
  @observable pausedChanged = false;
  @observable pausedDirty = false;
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
  @observable pausedOriginalLabel = "Continue original";
  @observable pausedOriginalShortcut: string | null = null;
  @observable pausedReviewInput: BreakpointDraftReviewInput | null = null;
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
  pausedFields!: HTMLDivElement;
  pausedMethodInput?: HTMLInputElement;
  pausedStatusInput?: HTMLInputElement;
  pausedFollowInput?: HTMLInputElement;
  pausedLocalStatusInput?: HTMLInputElement;
  pausedContinueButton?: HTMLButtonElement;
  pausedAbortButton?: HTMLButtonElement;
  pausedBodyEditor?: PausedBodyEditor;
  pausedHeadersEditor?: HeaderEditor;
  pausedLocalHeadersEditor?: HeaderEditor;
  pausedLocalButton?: HTMLButtonElement;
  private sentRequestInspection: PausedInspectorSource | null = null;
  private draft: PausedMessageDraft | null = null;
  private savedResponsesGeneration = 0;
  private pausedUrlPresentation = 0;
  private restorePausedUrlFocus: (() => boolean) | null = null;
  private cancelMountVisibilityWait: (() => void) | null = null;

  messageChanged(): void {
    this.closeFullUrl();
    const message = this.message;
    if (!message) {
      this.pausedReviewInput = null;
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
    this.placeEditor(this.pausedDirection === "Request" ? "request" : "response");
    this.pausedSide = this.pausedEditSide;
    this.pausedInspect = false;
    this.pausedInspection = null;
    this.sentRequestInspection =
      this.pausedEditSide === "response" ? breakpointSentInspection(message) : null;
    this.requestReferenceStage = "sent";
    this.submittedRequestChanged();
    const { requestHead } = detail;
    this.pausedHeaderConstraint =
      this.pausedDirection === "Request" && requestHead
        ? (fields) => validateRequestHost(fields, requestHead)
        : null;
    this.pausedHasHead =
      this.pausedDirection === "Request"
        ? Boolean(detail.requestHead)
        : Boolean(detail.responseHead);
    this.pausedHasBody = detail.bodyHex !== null;
    const hasBody = this.pausedHasBody;
    const scope = this.pausedHasHead
      ? hasBody
        ? "headers and body"
        : "headers only"
      : hasBody
        ? "body"
        : "message";
    const status = detail.responseHead?.status ?? detail.status;
    this.pausedContext = [
      this.pausedDirection + " " + scope,
      status ? `HTTP ${status}` : "",
      detail.caller ?? "Caller unknown",
    ]
      .filter(Boolean)
      .join(" · ");
    this.pausedCanFollow = detail.phase === "request-head" || detail.phase === "request-message";
    this.pausedBodyInfo = this.bodyInfo(detail);
    this.loadDraft(message.draft);
    this.releasedRequestChanged();
  }

  releasedRequestChanged(): void {
    if (this.releasedRequest) {
      this.pausedInspection = this.releasedRequest.submitted;
    }
  }

  followedResponseChanged(): void {
    this.updateChanges();
  }

  pauseBodyLimitChanged(): void {
    this.updateReviewInput();
  }

  submittedRequestChanged(): void {
    const current = this.message?.correlation;
    const submitted = this.submittedRequest;
    this.submittedRequestInspection =
      submitted &&
      this.pausedDirection === "Response" &&
      current?.exchangeId === submitted.correlation.exchangeId &&
      current.controllerId === submitted.correlation.controllerId
        ? submitted
        : null;
    if (!this.pausedLocalOpen) {
      this.showRequestStage(this.requestReferenceStage);
    }
  }

  chooseRequestStage(event: Event): void {
    this.showRequestStage((event.currentTarget as HTMLSelectElement).value);
  }

  private showRequestStage(stage: string): void {
    const submitted = stage === "submitted" ? this.submittedRequestInspection : null;
    this.requestReferenceStage = submitted ? "submitted" : "sent";
    this.requestReference = submitted ?? this.sentRequestInspection;
  }

  showPausedSide(event: CustomEvent<MessageSide>): void {
    this.pausedSide = event.detail;
  }

  rememberFocusedSide(side: MessageSide): void {
    this.pausedSide = side;
  }

  private placeEditor(side: MessageSide): void {
    this.pausedEditSide = side;
    this.pausedOtherSide = side === "request" ? "response" : "request";
  }

  togglePausedInspection(): void {
    if (!this.message || !this.draft) {
      return;
    }
    if (!this.pausedInspect) {
      this.pausedInspection = breakpointDraftInspection(this.message, this.draft);
    }
    this.pausedInspect = !this.pausedInspect;
  }

  applyDraftJson(event: CustomEvent<BreakpointJsonChange>): void {
    const { source, body } = event.detail;
    if (
      source !== this.pausedInspection ||
      !this.pausedInspect ||
      this.pausedBodyEditorHidden ||
      !this.draft?.body
    ) {
      event.preventDefault();
      return;
    }
    if (this.changeDraft({ ...this.draft, body })) {
      this.pausedBody = { ...body };
    } else {
      event.preventDefault();
    }
  }

  pausedBodySection?: HTMLElement;

  async editBody(): Promise<void> {
    if (!this.canEdit() || !this.pausedHasBody) {
      return;
    }
    this.pausedInspect = false;
    const current = await renderPresentation(this, () => [
      this.message,
      this.pausedInspect,
      this.pausedSide,
      this.pausedBodyNeedsStatus,
    ]);
    if (!current() || !this.canEdit()) {
      return;
    }
    if (this.pausedBodyNeedsStatus) {
      this.pausedStatusInput?.focus();
      this.pausedStatusInput?.select();
    } else if (this.pausedBodySection?.getClientRects().length) {
      this.pausedBodySection.scrollIntoView({ block: "start", inline: "nearest" });
      this.pausedBodyEditor?.focusEditor();
    }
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
    if (!encodings.length) {
      const before =
        size === 0 ? "Original body is empty" : sizeText && `Original body · ${sizeText}`;
      return [before, contentType].filter(Boolean).join(" · ");
    }
    const wire = wireSize === null ? "" : `${wireSize.toLocaleString()} wire bytes`;
    return [
      "Original body",
      sizeText ? `${sizeText} decoded` : "",
      contentType,
      `${encodings.join(", ")} on wire`,
      wire,
    ]
      .filter(Boolean)
      .join(" · ");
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
    this.updateBodyless();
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
      !this.releasedRequest &&
      Date.now() < this.message.detail.expiresAtUnixMs,
    );
  }

  private updateBodyless(expanded = this.pausedBodyEditor?.breakpointExpanded): void {
    const body = this.draft?.body;
    const detail = this.message?.detail;
    if (!detail) {
      return;
    }
    const evidence = responseBodyPresentation(detail, this.pausedStatus);
    const empty = !breakpointBodyHasBytes(body ?? null, this.pausedBodyType);
    const availability = evidence.originalEmpty ? "" : unavailableBodyNotice(detail);
    const testBody = canSendTestResponseBody(detail, this.pausedStatus);
    const emptyResponse = emptyResponseAtHeaders(detail);
    const testNotice = testBody
      ? "For testing, you can send a body with this response anyway."
      : emptyResponse && evidence.draftForbidden && !detail.allowTestResponseBody
        ? "Test bodies need a local HTTP/2 request or a fresh local HTTP/1 connection with Connection: close."
        : "";
    this.pausedBodylessNotice = [evidence.notice, testNotice, availability]
      .filter(Boolean)
      .join(" ");
    const addBody = emptyResponse && empty;
    this.pausedBodyNeedsStatus = addBody && !testBody && !statusAllowsNewBody(this.pausedStatus);
    this.pausedBodyEditorHidden =
      !expanded && empty && !testBody && (evidence.draftForbidden || this.pausedBodyNeedsStatus);
    if (this.pausedBodyNeedsStatus) {
      this.pausedBodyAction = "Change status to add a body";
    } else if (!this.pausedHasBody || this.pausedBodyEditorHidden) {
      this.pausedBodyAction = "";
    } else {
      this.pausedBodyAction =
        empty && testBody ? "Add test body" : addBody ? "Add body" : "Edit body";
    }
    this.pausedBodyRuleChoices =
      !evidence.originalEmpty &&
      !detail.bodyUnavailableReason &&
      !this.pausedHasBody &&
      detail.phase.endsWith("-head")
        ? detail.matchedRules
        : [];
  }

  editBodyRule(ruleId: string): void {
    if (
      !this.message ||
      this.busy ||
      !this.pausedBodyRuleChoices.some((rule) => rule.id === ruleId)
    ) {
      return;
    }
    this.$emit("breakpoint-edit-rule", {
      correlation: this.message.correlation,
      ruleId,
    } satisfies BreakpointEditRuleDetail);
  }

  async bodyExpansionChanged(event: CustomEvent<BreakpointBodyExpansion>): Promise<void> {
    const { expanded, restoreFocus } = event.detail;
    this.updateBodyless(expanded);
    if (!restoreFocus) {
      return;
    }
    const editor = this.pausedBodyEditor;
    if (!this.pausedBodyEditorHidden) {
      editor?.focusEditor();
      return;
    }
    const current = await renderPresentation(this, () => [
      this.message,
      this.pausedBodyEditor,
      this.pausedBodyEditorHidden,
    ]);
    if (current() && this.pausedBodyEditorHidden) {
      this.focusEditor();
    }
  }

  private updateChanges(): void {
    if (!this.message || !this.draft) {
      return;
    }
    const changes = messageChanges(this.draft, this.message.original, this.pausedBodyType);
    this.pausedChanged = changes.length > 0;
    this.pauseLocalDirty = localDraftChanged(this.draft.local, this.message.original.local);
    const follow = this.pausedCanFollow && this.draft.pauseResponse;
    this.pausedDirty = this.pausedChanged || follow || this.pauseLocalDirty;
    const testResponse =
      canSendTestResponseBody(this.message.detail, this.draft.status) &&
      breakpointBodyHasBytes(this.draft.body, this.pausedBodyType);
    this.pausedPrimaryLabel = this.pausedChanged
      ? testResponse
        ? "Send test response"
        : `Send edited ${this.pausedDirection.toLowerCase()}`
      : "";
    if (this.pausedChanged) {
      this.pausedOriginalLabel = "Send original";
    } else if (follow) {
      this.pausedOriginalLabel = "Continue and pause response";
    } else {
      this.pausedOriginalLabel = this.followedResponse ? "Continue response" : "Continue original";
    }
    this.pausedOriginalShortcut = follow && !this.pausedChanged ? "Control+Enter" : null;
    this.updateReviewInput();
  }

  private updateReviewInput(): void {
    const { message, draft } = this;
    this.pausedReviewInput =
      message && draft
        ? {
            message,
            draft,
            local: this.pausedLocalOpen,
            editedForward: this.pausedChanged,
            redactSensitive: Boolean(message.detail.draftRedactedHeaderNames?.length),
            bodyLimit: this.pauseBodyLimit,
          }
        : null;
  }

  private changeDraft(draft: PausedMessageDraft): boolean {
    if (!this.message || !this.canEdit()) {
      return false;
    }
    this.draft = draft;
    this.pausedValidationError = "";
    if (this.pausedInspect) {
      this.pausedInspection = breakpointDraftInspection(this.message, draft);
    }
    this.updateBodyless();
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

  async bodyChanged(local: boolean, event: CustomEvent<BreakpointBodyDraft>): Promise<void> {
    if (!this.draft || !this.canEdit()) {
      return;
    }
    const restoreFocus =
      !local && this.pausedBodyEditor?.matches(":focus-within") ? captureFocus(this) : null;
    const body = event.detail;
    this.changeDraft(
      local ? { ...this.draft, local: { ...this.draft.local, body } } : { ...this.draft, body },
    );
    if (restoreFocus && this.pausedBodyEditorHidden) {
      const current = await renderPresentation(this, () => [
        this.message,
        this.pausedBodyEditorHidden,
      ]);
      if (current() && restoreFocus()) {
        this.focusEditor();
      }
    }
  }

  followChanged(event: Event): void {
    this.setFollow((event.currentTarget as HTMLInputElement).checked);
  }

  pausedFollowChanged(): void {
    if (this.pausedFollowInput) {
      this.pausedFollowInput.checked = this.pausedFollow;
    }
  }

  expandedFollowChanged(event: CustomEvent<boolean>): void {
    this.setFollow(event.detail);
  }

  private setFollow(checked: boolean): void {
    if (!this.draft || !this.pausedCanFollow || !this.canEdit()) {
      return;
    }
    this.pausedFollow = checked;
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
    const message = this.message;
    if (!message || !this.draft || (open && !this.canEdit())) {
      return;
    }
    const focus = captureFocus(this);
    this.pausedLocalOpen = open;
    this.pausedInspect = false;
    this.pausedInspection = null;
    this.placeEditor(open ? "response" : "request");
    this.pausedSide = this.pausedEditSide;
    this.requestReference = open ? breakpointDraftInspection(message, message.original) : null;
    if (!open) {
      this.closeSavedResponses();
    }
    this.pausedValidationError = "";
    this.pausedHeaders = { ...this.draft.headers };
    this.pausedBody = this.draft.body ? { ...this.draft.body } : null;
    this.loadLocalDraft(this.draft.local);
    this.updateReviewInput();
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
    if (this.releasedRequest) {
      this.focusOutcome();
    } else if (this.expired) {
      this.focusOutcome(true);
    } else if (this.pausedMethodInput?.getClientRects().length) {
      this.pausedMethodInput.focus();
    } else if (this.pausedStatusInput?.getClientRects().length) {
      this.pausedStatusInput.focus();
    } else if (this.pausedBodyEditor?.getClientRects().length) {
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

  restoreAcceptedFollow(): { hadFocus: boolean } | null {
    const surface = this.pausedBodyEditor?.bodySurface;
    if (!surface?.expanded) {
      return null;
    }
    const hadFocus = surface.hasModalFocus();
    return surface.restore(false) ? { hadFocus } : null;
  }

  waitForEditorVisibility(): Promise<boolean> {
    const bodySurface =
      !this.expired &&
      !this.releasedRequest &&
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
    const editableTarget =
      path.includes(this.pausedFields) &&
      (target.closest(".monaco-editor")
        ? this.pausedBodyEditor?.hasTextFocus()
        : target.matches(":read-write"));
    const action = target.dataset.breakpointSend;
    const sendButton = action === "local" || action === "edited" || action === "continue";
    const followControl = target.matches("input[data-breakpoint-follow]");
    if (
      (!editableTarget && !sendButton && !followControl) ||
      path.some((node) => node instanceof HTMLElement && node.matches(":popover-open")) ||
      !this.canEdit() ||
      this.pauseSavedResponsesBusy ||
      (!sendButton && !this.pausedLocalOpen && !this.pausedChanged && !this.pausedFollow)
    ) {
      return;
    }
    event.preventDefault();
    event.stopPropagation();
    if (!event.repeat) {
      if (sendButton) {
        this.decide(action);
      } else {
        this.decide(this.pausedLocalOpen ? "local" : this.pausedChanged ? "edited" : "continue");
      }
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
        action = {
          action:
            this.pausedCanFollow && this.draft.pauseResponse
              ? "continue-and-pause-response"
              : "continue",
        };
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
