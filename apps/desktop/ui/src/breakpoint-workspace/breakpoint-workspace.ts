import { attr, observable } from "@microsoft/webui-framework";
import { invoke } from "@tauri-apps/api/core";
import "../breakpoint-rules/breakpoint-rules.js";
import "../paused-exchange/paused-exchange.js";
import type {
  BreakpointRulesElement,
  RulePauseContext,
} from "../breakpoint-rules/breakpoint-rules.js";
import {
  breakpointFromProcessInstance,
  type BreakpointRuleDraft,
} from "../breakpoint-rules/rule-model.js";
import { ListSelection } from "../list-selection.js";
import type {
  BreakpointCorrelation,
  BreakpointMatchReason,
  BreakpointOutcomeKind,
  BreakpointPauseSummary,
  BreakpointPhase,
  BreakpointSkip,
  BreakpointStatus,
  PausedExchange,
} from "../models.js";
import { breakpointAddress } from "../paused-exchange/address.js";
import { newPausedMessage, type PausedMessage } from "../paused-exchange/draft.js";
import type {
  BreakpointEditorChange,
  BreakpointEditorDecision,
  PausedExchangeElement,
} from "../paused-exchange/paused-exchange.js";
import {
  activeElement,
  captureFocus,
  capturePresentationIntent,
  captureRenderScope,
  renderPresentation,
} from "../rendering.js";
import { describeError } from "../utilities.js";
import { WorkspaceElement } from "../workspace-element.js";

interface PausedRow {
  key: string;
  decisionId: number;
  name: string;
  subtitle: string;
  deadline: string;
  selected: boolean;
  inspected: boolean;
  dirty: boolean;
  tabIndex: string;
}

interface SkippedRow {
  key: string;
  label: string;
}

type BatchEnd = "expired" | "continued" | "ended";

function exchangeCount(count: number): string {
  return `${count} ${count === 1 ? "exchange" : "exchanges"}`;
}

const phaseLabel: Record<BreakpointPhase, string> = {
  "request-head": "Request headers",
  "request-body": "Request body",
  "request-message": "Request message",
  "response-head": "Response headers",
  "response-body": "Response body",
  "response-message": "Response message",
};

const skipLabel: Record<BreakpointSkip["kind"], string> = {
  "body-too-large": "Skipped · body too large",
  "streaming-body": "Skipped · streaming body",
  "unsupported-body": "Skipped · body unreadable",
  "queue-full": "Skipped · pause queue full",
};

const outcomeLabel: Record<BreakpointOutcomeKind, string> = {
  continued: "Continued with the original message.",
  edited: "Continued with the edited message.",
  aborted: "Exchange aborted.",
  "timed-out": "Request closed when time ran out.",
  "client-disconnected": "The client disconnected before the exchange continued.",
  "controller-detached": "The breakpoint controller closed this exchange.",
  "responded-locally": "Sent a local response. The upstream server was skipped.",
};

function keyOf(
  item: Pick<BreakpointCorrelation, "exchangeId" | "phase" | "decisionId">,
  controllerId: string,
): string {
  return JSON.stringify([controllerId, item.exchangeId, item.phase, item.decisionId]);
}

function shortDeadline(expiresAt: number, now: number): string {
  const remaining = Math.max(0, Math.ceil((expiresAt - now) / 1000));
  return Math.floor(remaining / 60) + ":" + String(remaining % 60).padStart(2, "0");
}

export class BreakpointWorkspace extends WorkspaceElement {
  @attr view = "traffic";
  @attr theme = "system";
  @observable pausedExchanges: PausedRow[] = [];
  @observable breakpointText = "No paused exchanges.";
  @observable breakpointAccepting = false;
  @observable breakpointSpentRuleIds: string[] = [];
  @observable breakpointSkips: SkippedRow[] = [];
  @observable breakpointBodyLimit = 4 * 1024 * 1024;
  @observable selectedPause: BreakpointPauseSummary | null = null;
  @observable selectedMessage: PausedMessage | null = null;
  @observable selectedReasons: BreakpointMatchReason[] = [];
  @observable selectedExpired = false;
  @observable selectedDeadline = "";
  @observable selectedOutcome = "";
  @observable selectedDecisionError = "";
  @observable selectedDetailError = "";
  @observable selectedDetailLoading = false;
  @observable selectedSourceStatus = "";
  @observable rulePauseContext: RulePauseContext | null = null;
  @observable decisionBusy = false;
  @observable detailsOpen = false;
  @observable breakpointError = "";
  @observable batchFeedback = "";
  @observable batchClean = "";
  @observable batchDiscard = "";
  @observable batchSelection = "";
  @observable batchConfirmText = "";
  @observable batchConfirmDetail = "";
  @observable batchConfirmAction = "";
  breakpointManager!: HTMLElement;
  pausedQueue!: HTMLElement;
  pausedDetail!: HTMLElement;
  pausedEditor?: PausedExchangeElement;
  pausedPlaceholderContinue?: HTMLButtonElement;
  pausedPlaceholderAbort?: HTMLButtonElement;
  pausedPlaceholderOutcome?: HTMLParagraphElement;
  queueBack?: HTMLButtonElement;
  ruleControls!: BreakpointRulesElement;
  batchDialog!: HTMLDialogElement;
  batchCleanButton!: HTMLButtonElement;
  batchDiscardButton!: HTMLButtonElement;
  batchDismissButton!: HTMLButtonElement;
  batchSubmitButton!: HTMLButtonElement;
  private readonly selection = new ListSelection();
  private readonly cache = new Map<string, PausedMessage>();
  private readonly dirty = new Set<string>();
  private pending = new Map<string, BreakpointPauseSummary>();
  private decisionActionFocus: { button: HTMLButtonElement; current: () => boolean } | null = null;
  private selectedKey: string | null = null;
  private rulePauseKey: string | null = null;
  private controllerId: string | null = null;
  private attached = false;
  private refreshTask: Promise<boolean> | null = null;
  private detailTask: Promise<void> | null = null;
  private finishPendingDetailEntry: (() => void) | null = null;
  private sourceCheck: { key: string; result: Promise<unknown> } | null = null;
  private timer: number | undefined;
  private expiryTimer: number | undefined;
  private generation = 0;
  private admissionRevision = 0;
  private detailGeneration = 0;
  private navigation = 0;
  private confirmedBatch: BreakpointCorrelation[] = [];
  private readonly batchEnds = new Map<string, BatchEnd>();
  private batchExpiryTimer: number | undefined;
  private confirmOpener: HTMLElement | null = null;

  protected hydratedCallback(): void {
    void this.refreshBreakpoints();
  }

  viewChanged(): void {
    this.navigation++;
    if (this.view === "breakpoints") {
      void this.refreshBreakpoints();
    } else {
      this.resetSourceCheck();
      this.pausedEditor?.closeFullUrl();
      if (this.confirmedBatch.length) {
        this.dismissBatch(false);
      }
    }
  }

  private schedule(): void {
    window.clearTimeout(this.timer);
    if (
      this.isConnected &&
      (this.view === "breakpoints" || this.attached || this.pending.size || this.breakpointError)
    ) {
      this.timer = window.setTimeout(
        () => void this.refreshBreakpoints(),
        this.view === "breakpoints" ? 500 : 1000,
      );
    }
  }

  private selectionRows(now: number, outcomes?: BreakpointStatus["outcomes"]): void {
    const live = [...this.pending.entries()].filter(([, item]) => item.expiresAtUnixMs > now);
    const keys = new Set(live.map(([key]) => key));
    const focusedRow = this.pausedExchanges.some((row) => !keys.has(row.key))
      ? this.pausedQueue?.querySelector<HTMLTableRowElement>("tbody tr:focus")
      : null;
    for (const id of this.selection.ids) {
      if (!keys.has(id)) {
        this.selection.ids.delete(id);
      }
    }
    if (!this.selection.focused || !keys.has(this.selection.focused)) {
      this.selection.focused =
        this.selectedKey && keys.has(this.selectedKey) ? this.selectedKey : (live[0]?.[0] ?? null);
    }
    this.pausedExchanges = live.map(([key, item]) => ({
      key,
      decisionId: item.decisionId,
      name: breakpointAddress(item).label,
      subtitle: [phaseLabel[item.phase], item.status, item.caller ?? "Caller unknown"]
        .filter(Boolean)
        .join(" · "),
      deadline: shortDeadline(item.expiresAtUnixMs, now),
      selected: this.selection.ids.has(key),
      inspected: this.selectedKey === key,
      dirty: this.dirty.has(key),
      tabIndex: this.selection.focused === key ? "0" : "-1",
    }));
    const count = live.length;
    this.breakpointText = count
      ? `${count} paused ${count === 1 ? "exchange" : "exchanges"}`
      : "No paused exchanges.";
    const selected = this.selection.ids.size;
    const changed = [...this.selection.ids].filter((key) => this.dirty.has(key)).length;
    const clean = selected - changed;
    this.batchSelection = selected > 1 ? `${selected} selected` : "";
    this.batchClean = selected > 1 && clean ? `Continue ${clean} unedited` : "";
    this.batchDiscard =
      selected > 1 && changed
        ? `Discard ${changed} ${changed === 1 ? "draft" : "drafts"} and continue all ${selected}`
        : "";
    const focusedAction =
      (!this.batchClean && this.batchCleanButton?.matches(":focus") && this.batchCleanButton) ||
      (!this.batchDiscard && this.batchDiscardButton?.matches(":focus") && this.batchDiscardButton);
    this.updateBatchConfirmation(now, outcomes);
    const queueFocus = focusedRow ?? focusedAction;
    if (queueFocus) {
      void this.restoreQueueFocus(queueFocus);
    }
  }

  private renderBreakpoints(status: BreakpointStatus, admissionRevision: number): void {
    const now = Date.now();
    const previousController = this.controllerId;
    this.controllerId = status.controllerId;
    this.attached = status.enabled;
    if (admissionRevision === this.admissionRevision) {
      this.breakpointAccepting = status.accepting;
    }
    this.breakpointSpentRuleIds = status.spentRuleIds;
    this.breakpointBodyLimit = status.bodyLimit;
    this.breakpointSkips = status.skips
      .slice(-10)
      .reverse()
      .map((item, index) => ({
        key: `${item.exchangeId}-${item.phase}-${index}`,
        label: `${skipLabel[item.kind]} · ${phaseLabel[item.phase]} · ${item.matchedRules.map((rule) => rule.name).join(", ")}`,
      }));
    const controllerId = this.controllerId;
    this.pending = new Map(
      controllerId ? status.paused.map((item) => [keyOf(item, controllerId), item]) : [],
    );
    for (const key of this.cache.keys()) {
      if (!this.pending.has(key)) {
        this.cache.delete(key);
      }
    }
    for (const key of this.dirty) {
      if (!this.pending.has(key)) {
        this.dirty.delete(key);
      }
    }
    const selected = this.selectedPause;
    if (selected && this.selectedKey) {
      const current = this.pending.get(this.selectedKey);
      const outcome = status.outcomes.find((item) => {
        const owner = item.controllerId ?? previousController;
        return owner && keyOf(item, owner) === this.selectedKey;
      });
      this.updateSelectedExpiry(!current || current.expiresAtUnixMs <= now);
      if (outcome) {
        this.selectedOutcome = outcomeLabel[outcome.kind];
      } else if (
        !current &&
        (!this.selectedOutcome || this.selectedOutcome.startsWith("Time ran out."))
      ) {
        this.selectedOutcome =
          previousController && previousController !== controllerId
            ? outcomeLabel["controller-detached"]
            : "This exchange is no longer paused.";
      } else if (current && current.expiresAtUnixMs <= now && !this.selectedOutcome) {
        this.selectedOutcome = "Time ran out. Checking the exchange outcome…";
      }
      if (current && current.expiresAtUnixMs > now) {
        this.selectedDeadline = `Time remaining ${shortDeadline(current.expiresAtUnixMs, now)}`;
      }
    }
    this.selectionRows(now, status.outcomes);
    if (!this.selectedPause && this.pausedExchanges.length) {
      const initial = this.pausedExchanges[0]!.key;
      this.selection.replace(initial);
      this.inspect(initial);
      this.selectionRows(now);
    }
    this.updateRulePauseContext();
    this.scheduleExpiry();
    this.$emit("breakpoint-state-change", {
      enabled: status.enabled,
      count: this.pausedExchanges.length,
      paused: status.paused.filter((item) => item.expiresAtUnixMs > now),
    });
    this.schedule();
  }

  private scheduleExpiry(): void {
    window.clearTimeout(this.expiryTimer);
    const selected = this.selectedPause;
    const delay = selected ? selected.expiresAtUnixMs - Date.now() : 0;
    if (delay > 0 && !this.selectedExpired) {
      this.expiryTimer = window.setTimeout(() => this.expireSelected(), delay);
    }
  }

  private expireSelected(): void {
    if (this.selectedExpired) {
      return;
    }
    window.clearTimeout(this.expiryTimer);
    this.updateSelectedExpiry(true);
    this.selectedOutcome = "Time ran out. Checking the exchange outcome…";
    this.updateRulePauseContext();
    this.selectionRows(Date.now());
    void this.refreshBreakpoints();
  }

  private updateSelectedExpiry(expired: boolean): void {
    const becameExpired = expired && !this.selectedExpired && this.view === "breakpoints";
    const actionFocus = this.decisionActionFocus;
    const origin = becameExpired
      ? (this.pausedEditor?.shadowRoot?.activeElement ??
        this.pausedDetail?.querySelector(":focus") ??
        (actionFocus?.current() ? actionFocus.button : null))
      : null;
    this.selectedExpired = expired;
    if (becameExpired) {
      this.finishPendingDetailEntry?.();
    }
    if (origin instanceof HTMLElement) {
      void this.focusExpiredOutcome(origin);
    }
  }

  private async focusExpiredOutcome(origin: HTMLElement): Promise<void> {
    const scope = captureRenderScope(this, () => [this.view, this.selectedKey, this.navigation]);
    const intent = capturePresentationIntent(this);
    const current = (): boolean =>
      scope() &&
      intent.current() &&
      this.selectedExpired &&
      (!origin.getClientRects().length || origin.matches(":disabled"));
    try {
      await this.$whenRendered();
      if (!current()) {
        return;
      }
      const editor = this.pausedEditor;
      if (editor?.getClientRects().length) {
        if ((await editor.waitForMountVisibility()) && current() && editor === this.pausedEditor) {
          editor.focusOutcome(true);
        }
      } else if (this.pausedPlaceholderOutcome?.getClientRects().length) {
        this.pausedPlaceholderOutcome.focus();
      }
    } finally {
      intent.dispose();
    }
  }

  private correlation(item: BreakpointPauseSummary): BreakpointCorrelation | null {
    return this.controllerId
      ? {
          controllerId: this.controllerId,
          decisionId: item.decisionId,
          exchangeId: item.exchangeId,
          phase: item.phase,
        }
      : null;
  }

  private inspect(key: string): void {
    const item = this.pending.get(key);
    if (!item || this.selectedKey === key || item.expiresAtUnixMs <= Date.now()) {
      return;
    }
    this.resetSourceCheck();
    this.selectedKey = key;
    this.selectedPause = item;
    this.selectedReasons = item.matchedRules;
    this.selectedExpired = false;
    this.selectedOutcome = "";
    this.selectedDecisionError = "";
    this.selectedDeadline = `Time remaining ${shortDeadline(item.expiresAtUnixMs, Date.now())}`;
    this.selectedMessage = this.cache.get(key) ?? null;
    this.selectedDetailError = "";
    this.selectedDetailLoading = false;
    this.detailTask = null;
    this.detailGeneration++;
    this.scheduleExpiry();
    if (!this.selectedMessage && this.view === "breakpoints") {
      this.requestSelected();
    }
  }

  requestSelected(): void {
    if (this.detailTask || this.selectedMessage || this.selectedExpired || !this.selectedPause) {
      return;
    }
    const task = this.loadSelected();
    this.detailTask = task;
    void task.finally(() => {
      if (this.detailTask === task) {
        this.detailTask = null;
      }
    });
  }

  async loadSelected(): Promise<void> {
    const key = this.selectedKey;
    const item = this.selectedPause;
    if (
      !key ||
      !item ||
      this.selectedMessage ||
      this.selectedExpired ||
      this.selectedDetailLoading
    ) {
      return;
    }
    const correlation = this.correlation(item);
    if (!correlation || !this.pending.has(key)) {
      return;
    }
    const generation = ++this.detailGeneration;
    const current = (): boolean =>
      this.isConnected && generation === this.detailGeneration && key === this.selectedKey;
    const canApplyDetail = (): boolean => {
      if (!current() || this.selectedExpired) {
        return false;
      }
      if (item.expiresAtUnixMs <= Date.now()) {
        this.expireSelected();
        return false;
      }
      return true;
    };
    this.selectedDetailLoading = true;
    this.selectedDetailError = "";
    try {
      const detail = await invoke<PausedExchange>("breakpoint_detail", { correlation });
      if (!canApplyDetail()) {
        return;
      }
      const message = newPausedMessage(correlation, detail);
      if (!canApplyDetail()) {
        return;
      }
      const origin = this.pausedDetail?.querySelector<HTMLButtonElement>("button:focus");
      this.cache.set(key, message);
      this.selectedMessage = message;
      if (!this.decisionBusy && origin) {
        if (origin === this.pausedPlaceholderContinue) {
          void this.focusLoadedDecision(key, "continue", origin);
        } else if (origin === this.pausedPlaceholderAbort) {
          void this.focusLoadedDecision(key, "abort", origin);
        }
      }
    } catch (error: unknown) {
      if (canApplyDetail()) {
        this.selectedDetailError = "Could not load the paused message. " + describeError(error);
        void this.refreshBreakpoints();
      }
    } finally {
      if (current()) {
        this.selectedDetailLoading = false;
      }
    }
  }

  private async focusLoadedDecision(
    key: string,
    action: "continue" | "abort",
    origin: HTMLButtonElement,
  ): Promise<void> {
    const scope = captureRenderScope(this, () => [
      this.view,
      this.selectedKey,
      this.navigation,
      this.detailGeneration,
    ]);
    const intent = capturePresentationIntent(this);
    const actionFocus = {
      button: origin,
      current: () => scope() && intent.current() && this.view === "breakpoints",
    };
    this.decisionActionFocus = actionFocus;
    const current = (): boolean =>
      this.decisionActionFocus === actionFocus &&
      actionFocus.current() &&
      !this.decisionBusy &&
      !this.selectedExpired &&
      this.live(key);
    try {
      await this.$whenRendered();
      if (!current()) {
        return;
      }
      const editor = this.pausedEditor;
      if (editor) {
        if ((await editor.waitForMountVisibility()) && current() && editor === this.pausedEditor) {
          editor.focusOriginalDecision(action);
        }
      } else if (origin.getClientRects().length && !origin.disabled) {
        origin.focus({ preventScroll: true });
      }
    } finally {
      intent.dispose();
      if (this.decisionActionFocus === actionFocus) {
        this.decisionActionFocus = null;
      }
    }
  }

  refreshBreakpoints(): Promise<boolean> {
    if (this.refreshTask) {
      return this.refreshTask;
    }
    if (this.decisionBusy) {
      this.schedule();
      return Promise.resolve(false);
    }
    const task = this.readStatus();
    this.refreshTask = task;
    void task.finally(() => {
      if (this.refreshTask === task) {
        this.refreshTask = null;
      }
    });
    return task;
  }

  onRulesChanged(event: CustomEvent<boolean | undefined>): void {
    if (typeof event.detail === "boolean") {
      this.admissionRevision++;
      this.breakpointAccepting = event.detail;
    }
    void this.refreshBreakpoints();
  }

  private async readStatus(): Promise<boolean> {
    const generation = this.generation;
    const admissionRevision = this.admissionRevision;
    try {
      const status = await invoke<BreakpointStatus>("breakpoint_status");
      if (generation !== this.generation || !this.isConnected) {
        return false;
      }
      this.breakpointError = "";
      this.renderBreakpoints(status, admissionRevision);
      if (this.view === "breakpoints" && !this.selectedDetailError) {
        this.requestSelected();
      }
      return true;
    } catch (error: unknown) {
      if (generation === this.generation && this.isConnected) {
        this.breakpointError = "Queue refresh failed. " + describeError(error);
        this.selectionRows(Date.now());
      }
      return false;
    } finally {
      this.schedule();
    }
  }

  async openRule(draft: BreakpointRuleDraft): Promise<boolean> {
    const current = await renderPresentation(this, () => [this.view, this.navigation]);
    return (
      current() &&
      this.view === "breakpoints" &&
      Boolean(this.ruleControls) &&
      this.ruleControls.openDraft(draft, this.focusFallback())
    );
  }

  editRule(ruleId: string): void {
    this.rulePauseKey = this.selectedKey;
    this.updateRulePauseContext();
    void this.ruleControls.editRule(ruleId, this.focusFallback(), true);
  }

  private updateRulePauseContext(): void {
    if (!this.rulePauseKey || this.rulePauseKey !== this.selectedKey || !this.selectedPause) {
      return;
    }
    const context = {
      label: this.selectedPause.phase.startsWith("request") ? "Paused request" : "Paused response",
      deadline: this.selectedDeadline,
      outcome: this.selectedOutcome,
    };
    if (
      context.deadline !== this.rulePauseContext?.deadline ||
      context.outcome !== this.rulePauseContext?.outcome ||
      context.label !== this.rulePauseContext?.label
    ) {
      this.rulePauseContext = context;
    }
  }

  breakOnProcess(): void {
    const pause = this.selectedPause;
    if (pause?.callerInstance && !this.selectedExpired) {
      void this.openRule(breakpointFromProcessInstance(pause.caller, pause.callerInstance));
    }
  }

  private focusFallback(): HTMLElement {
    return this.queueBack?.getClientRects().length ? this.queueBack : this.pausedQueue;
  }

  selectPaused(exchangeId: string): boolean {
    const key = [...this.pending].find(
      ([, item]) => item.exchangeId === exchangeId && item.expiresAtUnixMs > Date.now(),
    )?.[0];
    if (!key) {
      return false;
    }
    this.navigation++;
    this.selection.replace(key);
    this.detailsOpen = true;
    this.inspect(key);
    this.selectionRows(Date.now());
    return true;
  }

  async focusSelectedPause(): Promise<void> {
    if (this.selectedKey && this.view === "breakpoints") {
      await this.activate(this.selectedKey, true);
    }
  }

  private resetSourceCheck(): void {
    this.sourceCheck = null;
    this.selectedSourceStatus = "";
  }

  async showSource(): Promise<void> {
    const key = this.selectedKey;
    const pause = this.selectedPause;
    if (!key || !pause || this.view !== "breakpoints") {
      return;
    }
    const scope = captureRenderScope(this, () => [this.view, this.selectedKey, this.navigation]);
    const intent = capturePresentationIntent(this);
    const check = {
      key,
      result:
        this.sourceCheck?.key === key
          ? this.sourceCheck.result
          : invoke("session_detail", { id: pause.exchangeId }),
    };
    this.sourceCheck = check;
    this.selectedSourceStatus = "Checking Traffic…";
    const current = () => this.sourceCheck === check && scope() && intent.current();
    let status = "";
    try {
      await check.result;
      if (current()) {
        this.$emit("source-traffic-request", pause.exchangeId);
      }
    } catch (error: unknown) {
      if (current()) {
        status = "Could not open this exchange in Traffic. " + describeError(error);
      }
    } finally {
      intent.dispose();
      if (this.sourceCheck === check) {
        this.sourceCheck = null;
        this.selectedSourceStatus = status;
      }
    }
  }

  async choosePaused(key: string, event: MouseEvent): Promise<void> {
    if (!this.live(key)) {
      return;
    }
    this.navigation++;
    this.selection.choose(
      key,
      this.pausedExchanges.map((item) => item.key),
      event,
    );
    if (event.ctrlKey || event.metaKey || event.shiftKey) {
      this.selectionRows(Date.now());
      return;
    }
    await this.activate(key, false);
  }

  private compactLayout(): boolean {
    return (
      getComputedStyle(this.breakpointManager).getPropertyValue("--breakpoint-compact").trim() ===
      "1"
    );
  }

  followPaneFocus(details: boolean): void {
    if (!this.compactLayout()) {
      this.detailsOpen = details;
    }
  }

  private async activate(key: string, keyboard: boolean): Promise<void> {
    if (!this.live(key)) {
      this.selectionRows(Date.now());
      return;
    }
    if (this.compactLayout()) {
      this.detailsOpen = true;
    }
    this.inspect(key);
    if (this.selectedKey === key && !this.selectedMessage && !this.selectedDetailError) {
      this.requestSelected();
    }
    const loading = this.detailTask;
    this.selectionRows(Date.now());
    const scope = () => [
      this.view,
      this.selectedKey,
      this.detailsOpen,
      this.navigation,
      this.compactLayout(),
    ];
    let current = captureRenderScope(this, scope);
    let intent = capturePresentationIntent(this);
    let fallback: HTMLButtonElement | null = null;
    let fallbackBlurred = false;
    let finishDetailWait: (() => void) | null = null;
    const markFallbackBlurred = (): void => {
      fallbackBlurred = true;
      finishDetailWait?.();
    };
    const canFocus = (): boolean => !fallbackBlurred && current() && intent.current();
    try {
      await this.$whenRendered();
      if (!canFocus()) {
        return;
      }
      if (!keyboard) {
        if (this.queueBack?.getClientRects().length) {
          this.queueBack.focus();
        }
        return;
      }
      const needsDetail = !this.pausedEditor;
      const back = this.queueBack?.getClientRects().length ? this.queueBack : null;
      if (back || needsDetail) {
        if (back) {
          back.focus();
          if (back.matches(":focus")) {
            fallback = back;
            fallback.addEventListener("blur", markFallbackBlurred, { once: true });
          }
        } else {
          this.focusQueue();
        }
        current = captureRenderScope(this, scope);
        intent.dispose();
        intent = capturePresentationIntent(this);
      }
      if (needsDetail) {
        if (!this.selectedExpired) {
          if (!loading) {
            return;
          }
          let detailReady = loading;
          if (fallback) {
            // The placeholder can show the outcome before the detail request returns.
            const stopped = Promise.withResolvers<void>();
            finishDetailWait = stopped.resolve;
            this.finishPendingDetailEntry = finishDetailWait;
            detailReady = Promise.race([loading, stopped.promise]);
          }
          await detailReady;
        }
        if (!canFocus()) {
          return;
        }
        await this.$whenRendered();
      }
      if (!canFocus()) {
        return;
      }
      const editor = this.pausedEditor;
      if (editor) {
        if (
          (await editor.waitForEditorVisibility()) &&
          canFocus() &&
          editor === this.pausedEditor
        ) {
          editor.focusEditor();
        }
      } else if (
        fallback &&
        this.selectedExpired &&
        this.pausedPlaceholderOutcome?.getClientRects().length
      ) {
        this.pausedPlaceholderOutcome.focus();
      }
    } finally {
      if (this.finishPendingDetailEntry === finishDetailWait) {
        this.finishPendingDetailEntry = null;
      }
      fallback?.removeEventListener("blur", markFallbackBlurred);
      intent.dispose();
    }
  }

  async backToQueue(): Promise<void> {
    this.navigation++;
    const focus = captureFocus(this);
    this.detailsOpen = false;
    const current = captureRenderScope(this, () => [
      this.view,
      this.selectedKey,
      this.detailsOpen,
      this.navigation,
    ]);
    await this.$whenRendered();
    if (current() && focus()) {
      this.focusQueue();
    }
  }

  private focusQueue(): void {
    const row = this.pausedQueue.querySelector<HTMLElement>('tr[tabindex="0"]');
    (row ?? this.pausedQueue).focus();
  }

  private async restoreQueueFocus(previous: HTMLElement): Promise<void> {
    const current = await renderPresentation(this, () => [
      this.view,
      this.detailsOpen,
      this.navigation,
    ]);
    if (
      current() &&
      !previous.getClientRects().length &&
      this.pausedQueue.getClientRects().length
    ) {
      this.focusQueue();
    }
  }

  async queueKeyboard(key: string, event: KeyboardEvent): Promise<void> {
    const focus = captureFocus(this);
    const order = this.pausedExchanges.map((item) => item.key);
    if (!this.selection.key(key, order, event)) {
      return;
    }
    this.navigation++;
    if (
      (event.key === "Enter" || event.key === " ") &&
      !event.ctrlKey &&
      !event.metaKey &&
      !event.shiftKey
    ) {
      await this.activate(key, true);
      return;
    }
    if (!event.ctrlKey && !event.metaKey && !event.shiftKey && this.selection.focused) {
      this.inspect(this.selection.focused);
    }
    this.selectionRows(Date.now());
    const current = captureRenderScope(this, () => [
      this.view,
      this.selectedKey,
      this.detailsOpen,
      this.navigation,
    ]);
    await this.$whenRendered();
    if (current() && focus()) {
      this.focusQueue();
    }
  }

  onDraftChange(event: CustomEvent<BreakpointEditorChange>): void {
    const { correlation, draft, dirty } = event.detail;
    const key = keyOf(correlation, correlation.controllerId);
    const original = this.cache.get(key);
    if (!original || !this.pending.has(key)) {
      return;
    }
    this.cache.set(key, { ...original, draft });
    if (dirty) {
      this.dirty.add(key);
    } else {
      this.dirty.delete(key);
    }
    if (key === this.selectedKey) {
      this.selectedDecisionError = "";
    }
    this.selectionRows(Date.now());
  }

  onDecision(event: CustomEvent<BreakpointEditorDecision>): void {
    const { correlation, action } = event.detail;
    const key = keyOf(correlation, correlation.controllerId);
    if (this.decisionBusy || key !== this.selectedKey || !this.live(key)) {
      return;
    }
    void this.sendDecision(
      "decide_desktop_breakpoint",
      { correlation, action },
      [correlation],
      false,
    );
  }

  decideBeforeLoading(kind: "continue" | "abort", event: MouseEvent): void {
    const pending = this.selectedPause;
    const correlation = pending ? this.correlation(pending) : null;
    if (
      !correlation ||
      this.decisionBusy ||
      !this.live(keyOf(correlation, correlation.controllerId))
    ) {
      return;
    }
    const action =
      kind === "continue"
        ? { action: "continue" }
        : { action: "abort", reason: "aborted by Transmog operator" };
    void this.sendDecision(
      "decide_desktop_breakpoint",
      { correlation, action },
      [correlation],
      false,
      event.currentTarget === activeElement(this.ownerDocument)
        ? { placeholderAction: kind }
        : undefined,
    );
  }

  private live(key: string): boolean {
    const item = this.pending.get(key);
    return Boolean(item && item.expiresAtUnixMs > Date.now());
  }

  private selectedCorrelations(includeDrafts: boolean): BreakpointCorrelation[] {
    return [...this.selection.ids].flatMap((key) => {
      const item = this.pending.get(key);
      const correlation = item ? this.correlation(item) : null;
      return correlation && this.live(key) && (includeDrafts || !this.dirty.has(key))
        ? [correlation]
        : [];
    });
  }

  continueClean(event: MouseEvent): void {
    const correlations = this.selectedCorrelations(false);
    if (correlations.length && !this.decisionBusy) {
      const button = event.currentTarget as HTMLButtonElement;
      void this.sendDecision(
        "continue_breakpoints",
        { correlations },
        correlations,
        true,
        button.matches(":focus") ? { queueAction: button } : undefined,
      );
    }
  }

  async confirmDiscard(event: MouseEvent): Promise<void> {
    const correlations = this.selectedCorrelations(true);
    if (!correlations.length || this.confirmedBatch.length || this.decisionBusy) {
      return;
    }
    this.confirmedBatch = correlations;
    this.confirmOpener = event.currentTarget as HTMLElement;
    this.updateBatchConfirmation(Date.now());
    const current = await renderPresentation(this, () => [
      this.view,
      this.navigation,
      this.confirmedBatch,
    ]);
    if (current() && !this.batchDialog.open) {
      this.batchDialog.showModal();
    } else if (this.confirmedBatch === correlations) {
      this.dismissBatch(false);
    }
  }

  private updateBatchConfirmation(
    now: number,
    outcomes: BreakpointStatus["outcomes"] = [],
  ): BreakpointCorrelation[] {
    if (!this.confirmedBatch.length) {
      return [];
    }
    const survivors: BreakpointCorrelation[] = [];
    const counts = { expired: 0, continued: 0, ended: 0 };
    let drafts = 0;
    let nextExpiry = Infinity;
    for (const correlation of this.confirmedBatch) {
      const key = keyOf(correlation, correlation.controllerId);
      const item = this.pending.get(key);
      const observed = outcomes.find(
        (outcome) => keyOf(outcome, outcome.controllerId ?? correlation.controllerId) === key,
      );
      let end = this.batchEnds.get(key);
      if (observed) {
        end =
          observed.kind === "timed-out"
            ? "expired"
            : ["continued", "edited", "responded-locally"].includes(observed.kind)
              ? "continued"
              : "ended";
      } else if (!end && (!item || item.expiresAtUnixMs <= now)) {
        end = item ? "expired" : "ended";
      }
      if (end) {
        this.batchEnds.set(key, end);
        counts[end]++;
      } else if (item) {
        survivors.push(correlation);
        drafts += Number(this.dirty.has(key));
        nextExpiry = Math.min(nextExpiry, item.expiresAtUnixMs);
      }
    }
    window.clearTimeout(this.batchExpiryTimer);
    if (Number.isFinite(nextExpiry)) {
      this.batchExpiryTimer = window.setTimeout(() => {
        this.selectionRows(Date.now());
        void this.refreshBreakpoints();
      }, nextExpiry - now);
    }

    const moveFocus = !survivors.length && this.batchSubmitButton.matches(":focus");
    this.batchConfirmText = survivors.length
      ? `Continue ${exchangeCount(survivors.length)}?`
      : "No selected exchanges are still paused";
    this.batchConfirmDetail = [
      counts.expired ? `${exchangeCount(counts.expired)} expired.` : "",
      counts.continued ? `${exchangeCount(counts.continued)} already continued.` : "",
      counts.ended
        ? `${exchangeCount(counts.ended)} ${counts.ended === 1 ? "is" : "are"} no longer paused.`
        : "",
      survivors.length === 1
        ? "The remaining exchange will continue with its original message."
        : survivors.length
          ? "The remaining exchanges will continue with their original messages."
          : "",
    ]
      .filter(Boolean)
      .join(" ");
    this.batchConfirmAction = survivors.length
      ? drafts
        ? `Discard ${drafts} ${drafts === 1 ? "draft" : "drafts"} and continue`
        : survivors.length === 1
          ? "Continue original"
          : "Continue original messages"
      : "";
    if (moveFocus) {
      void this.focusBatchClose();
    }
    return survivors;
  }

  private async focusBatchClose(): Promise<void> {
    const current = captureRenderScope(this, () => [this.view, this.confirmedBatch]);
    const focus = captureFocus(this);
    await this.$whenRendered();
    if (
      current() &&
      this.batchDialog.open &&
      !this.batchConfirmAction &&
      (focus() || this.batchDialog.matches(":focus"))
    ) {
      this.batchDismissButton.focus();
    }
  }

  cancelBatch(event: Event): void {
    event.preventDefault();
    this.dismissBatch();
  }

  dismissBatch(restoreFocus = true): void {
    const opener = this.confirmOpener;
    this.confirmOpener = null;
    this.confirmedBatch = [];
    this.batchEnds.clear();
    window.clearTimeout(this.batchExpiryTimer);
    if (this.batchDialog?.open) {
      this.batchDialog.close();
      if (restoreFocus && opener) {
        void this.restoreBatchFocus(opener);
      }
    }
  }

  private async restoreBatchFocus(opener: HTMLElement): Promise<void> {
    const current = captureRenderScope(this, () => [
      this.view,
      this.navigation,
      this.confirmedBatch,
    ]);
    const focus = captureFocus(this);
    await this.$whenRendered();
    if (current() && focus() && this.view === "breakpoints" && !this.batchDialog.open) {
      const target =
        opener.getClientRects().length && !opener.matches(":disabled")
          ? opener
          : this.focusFallback();
      target.focus();
    }
  }

  discardAndContinue(): void {
    if (!this.batchDialog.open || this.decisionBusy) {
      return;
    }
    const reviewed = `${this.batchConfirmText} ${this.batchConfirmAction}`;
    const correlations = this.updateBatchConfirmation(Date.now());
    if (
      !correlations.length ||
      reviewed !== `${this.batchConfirmText} ${this.batchConfirmAction}`
    ) {
      return;
    }
    this.dismissBatch();
    void this.sendDecision("continue_breakpoints", { correlations }, correlations, true);
  }

  private async sendDecision(
    command: string,
    input: Record<string, unknown>,
    correlations: BreakpointCorrelation[],
    batch: boolean,
    {
      queueAction,
      placeholderAction,
    }: { queueAction?: HTMLButtonElement; placeholderAction?: "continue" | "abort" } = {},
  ): Promise<void> {
    const key = this.selectedKey;
    const focus = captureFocus(this);
    const focused = batch ? null : activeElement(this.ownerDocument);
    const actionButton = queueAction ?? (focused instanceof HTMLButtonElement ? focused : null);
    const actionIntent = actionButton ? capturePresentationIntent(this) : null;
    const navigation = this.navigation;
    const generation = ++this.generation;
    const admissionRevision = this.admissionRevision;
    const decisionActionFocus =
      !queueAction && actionButton && actionIntent
        ? {
            button: actionButton,
            current: () =>
              key === this.selectedKey && navigation === this.navigation && actionIntent.current(),
          }
        : null;
    this.decisionActionFocus = decisionActionFocus;
    this.decisionBusy = true;
    this.selectedDecisionError = "";
    this.batchFeedback = "";
    try {
      const status = await invoke<BreakpointStatus>(command, input);
      if (!this.isConnected || generation !== this.generation) {
        return;
      }
      this.renderBreakpoints(status, admissionRevision);
      if (batch) {
        const continued = correlations.filter((item) =>
          status.outcomes.some(
            (result) =>
              result.decisionId === item.decisionId &&
              result.exchangeId === item.exchangeId &&
              result.phase === item.phase &&
              result.kind === "continued" &&
              (result.controllerId === undefined || result.controllerId === item.controllerId),
          ),
        ).length;
        this.batchFeedback = `Continued ${continued} ${continued === 1 ? "exchange" : "exchanges"} with the original messages.`;
      }
    } catch (error: unknown) {
      if (generation !== this.generation || !this.isConnected) {
        return;
      }
      if (batch) {
        this.batchFeedback = "Could not continue the selection. " + describeError(error);
      } else if (key === this.selectedKey) {
        this.selectedDecisionError = "Decision failed. " + describeError(error);
      }
    } finally {
      const restoreAction = actionIntent?.current();
      actionIntent?.dispose();
      if (this.decisionActionFocus === decisionActionFocus) {
        this.decisionActionFocus = null;
      }
      if (generation === this.generation && this.isConnected) {
        this.decisionBusy = false;
        void this.refreshBreakpoints();
        const canRetry = () =>
          key &&
          key === this.selectedKey &&
          !this.selectedExpired &&
          this.selectedDecisionError &&
          this.live(key);
        if (actionButton && (queueAction || canRetry())) {
          if (restoreAction && this.view === "breakpoints" && navigation === this.navigation) {
            if (placeholderAction && key) {
              await this.focusLoadedDecision(key, placeholderAction, actionButton);
            } else {
              const current = await renderPresentation(this, () => [
                this.view,
                this.navigation,
                this.generation,
              ]);
              if (
                current() &&
                (queueAction ? this.pausedQueue.getClientRects().length : canRetry())
              ) {
                if (actionButton.getClientRects().length && !actionButton.disabled) {
                  actionButton.focus({ preventScroll: true });
                } else if (queueAction) {
                  this.focusQueue();
                }
              }
            }
          }
        } else if (
          !decisionActionFocus &&
          this.selectedExpired &&
          key === this.selectedKey &&
          this.view === "breakpoints"
        ) {
          await this.$whenRendered();
          if (
            this.isConnected &&
            navigation === this.navigation &&
            this.selectedExpired &&
            focus()
          ) {
            if (this.pausedEditor?.getClientRects().length) {
              this.pausedEditor.focusOutcome();
            } else if (this.pausedPlaceholderOutcome?.getClientRects().length) {
              this.pausedPlaceholderOutcome.focus();
            }
          }
        }
      }
    }
  }

  disconnectedCallback(): void {
    window.clearTimeout(this.timer);
    window.clearTimeout(this.expiryTimer);
    this.dismissBatch(false);
    this.generation++;
    this.detailGeneration++;
    super.disconnectedCallback();
  }
}

BreakpointWorkspace.define("breakpoint-workspace");
