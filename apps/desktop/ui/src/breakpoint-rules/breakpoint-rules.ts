import { observable, WebUIElement } from "@microsoft/webui-framework";
import { invoke } from "@tauri-apps/api/core";
import { captureFocus, capturePresentationIntent, captureRenderScope } from "../rendering.js";
import type { BreakpointRearm } from "../models.js";
import { describeError } from "../utilities.js";
import {
  conditionsOf,
  fieldGroups,
  fieldIssue,
  fields,
  initialRuleDraft,
  operatorNames,
  ruleScope,
  type BreakpointCondition,
  type BreakpointField,
  type BreakpointFilter,
  type BreakpointOperator,
  type BreakpointRule,
  type BreakpointRuleConfiguration,
  type BreakpointRuleDraft,
  type BreakpointRulePreview,
} from "./rule-model.js";

type ConditionComparison = BreakpointOperator | "host-subdomains";
type EditorCondition = BreakpointCondition & {
  key: number;
  label: string;
  comparison: ConditionComparison;
  comparisons: { value: ConditionComparison; label: string }[];
  issue: string;
  named: boolean;
  hint: string;
  inputMode: "numeric" | "text";
  processLabel: string;
};
type EditorGroup = Omit<BreakpointFilter, "groups" | "conditions"> & {
  key: number;
  level: number;
  parent: number;
  appAlternatives: boolean;
  matchDescription: string;
  conditions: EditorCondition[];
  groups: EditorGroup[];
};
type EditorDraft = Omit<BreakpointRuleDraft, "filter"> & { filter: EditorGroup };
type EditorField = "name" | "direction" | "mode" | "capture";
type RulePrompt = "none" | "discard" | "remove";
type ProcessChoice = { name: string; pid: number; instance: string };
type DraftSession = {
  id: string;
  baseline: EditorDraft;
  saved: BreakpointRule | null;
  allTraffic: boolean;
  returnTo: Element | null;
  fallback: HTMLElement | undefined;
};

const selectableFields = (Object.keys(fields) as BreakpointField[]).filter(
  (field) => field !== "traffic-unavailable" && field !== "host-subdomains",
);

const directions: Record<BreakpointRule["direction"], string> = {
  request: "Request",
  response: "Response",
  both: "Request and its response",
};

function wireFilter({ mode, negate, conditions, groups }: EditorGroup): BreakpointFilter {
  return {
    mode,
    ...(negate && { negate }),
    conditions: conditions.map(({ field, op, name, value, upper, negate }) => ({
      field,
      op,
      ...(fields[field].named && { name: name ?? "" }),
      ...(op !== "present" && { value: value ?? "" }),
      ...(op === "range" && { upper: upper ?? "" }),
      ...(negate && { negate }),
    })),
    groups: groups.map(wireFilter),
  };
}

function groupIssue(group: EditorGroup): string {
  if (!group.conditions.length && !group.groups.length) {
    return "Add a condition or explicitly choose All traffic.";
  }
  return (
    group.conditions.find((condition) => condition.issue)?.issue ??
    group.groups.map(groupIssue).find(Boolean) ??
    ""
  );
}

function rowStatus(
  rule: BreakpointRule,
  accepting: boolean,
  spent: boolean,
  savedOff: boolean,
): string {
  if (!rule.enabled) {
    return "Off";
  }
  if (spent) {
    return "Matched once";
  }
  if (!accepting) {
    return savedOff ? "Pause new matches is off" : "Pausing is inactive";
  }
  return rule.mode === "next" ? "Waiting for match" : "Watching";
}

function focusedElement(document: Document): Element | null {
  let active = document.activeElement;
  while (active?.shadowRoot?.activeElement) {
    active = active.shadowRoot.activeElement;
  }
  return active;
}

export interface RulePauseContext {
  label: string;
  deadline: string;
  outcome: string;
}

export interface BreakpointRuleRearm {
  id: string;
  name: string;
  completion: Promise<BreakpointRearm | null>;
}

export interface BreakpointRuleSummary {
  count: number;
  hasEnabled: boolean;
  busy: boolean;
  enabledIds: string[];
  error: string;
}

export interface BreakpointRuleAdmission {
  accepting: boolean;
  externalControllerActive: boolean;
}

type BreakpointRuleUpdate = BreakpointRuleConfiguration & BreakpointRuleAdmission;

export class BreakpointRulesElement extends WebUIElement {
  @observable rulesVisible = false;
  @observable accepting = false;
  @observable admissionKnown = false;
  @observable spentRuleIds: string[] = [];
  @observable ruleRows: (BreakpointRule & {
    scope: string;
    pause: string;
    status: string;
    spent: boolean;
  })[] = [];
  @observable configuration: BreakpointRuleConfiguration | null = null;
  @observable rulesError = "";
  @observable rulesBusy = false;
  @observable savingWhilePausingOff = false;
  @observable timeoutSeconds = "";
  @observable timeoutDirty = false;
  @observable draft: EditorDraft | null = null;
  @observable rootGroups: EditorGroup[] = [];
  @observable editing = false;
  @observable ruleEditFromPause = false;
  @observable rulePauseContext: RulePauseContext | null = null;
  @observable allTraffic = false;
  @observable draftBusy = false;
  @observable draftDirty = false;
  @observable canSave = false;
  @observable draftIssue = "";
  @observable draftError = "";
  @observable dialogPrompt: RulePrompt = "none";
  @observable pickerGroup = -1;
  @observable fieldSearch = "";
  @observable fieldResults: { label: string; fields: { id: BreakpointField; label: string }[] }[] =
    [];
  @observable processTarget: { group: number; key: number } | null = null;
  @observable processSearch = "";
  @observable processStatus = "";
  @observable processOptions: (ProcessChoice & { label: string })[] = [];
  @observable previewBusy = false;
  @observable preview: BreakpointRulePreview | null = null;
  @observable previewStatus = "";
  dialog!: HTMLDialogElement;
  timeoutForm!: HTMLFormElement;
  newRuleButton!: HTMLButtonElement;
  nameInput!: HTMLInputElement;
  private key = 0;
  private presentation = 0;
  private configurationRead = 0;
  private timeoutEdit = 0;
  private previewRead = 0;
  private session: DraftSession | null = null;
  private confirmationFocus: HTMLElement | null = null;
  private processCandidates: ProcessChoice[] = [];
  private readonly processLabels = new Map<string, string>();

  protected hydratedCallback(): void {
    void this.refreshRules();
  }

  acceptingChanged(): void {
    this.updateRows();
  }
  admissionKnownChanged(): void {
    this.updateRows();
  }
  spentRuleIdsChanged(): void {
    this.updateRows();
  }
  configurationChanged(): void {
    this.updateRows();
    this.publishSummary();
  }
  rulesBusyChanged(): void {
    this.publishSummary();
  }
  rulesErrorChanged(): void {
    this.publishSummary();
  }

  private publishSummary(): void {
    const rules = this.configuration?.rules ?? [];
    const enabledIds = rules.filter((rule) => rule.enabled).map((rule) => rule.id);
    this.$emit("breakpoint-rule-summary", {
      count: rules.length,
      hasEnabled: enabledIds.length > 0,
      busy: this.rulesBusy,
      enabledIds,
      error: this.rulesError,
    } satisfies BreakpointRuleSummary);
  }

  private updateRows(): void {
    const rules = this.configuration?.rules ?? [];
    const savedOff = this.configuration?.pauseNewMatches === false;
    this.ruleRows = rules.map((rule) => {
      const spent = rule.mode === "next" && (this.spentRuleIds?.includes(rule.id) ?? false);
      const frequency = rule.mode === "next" ? "Next match" : "Every match";
      const message = rule.capture === "head" ? "Headers" : "Headers and body";
      return {
        ...rule,
        status: this.admissionKnown ? rowStatus(rule, this.accepting, spent, savedOff) : "",
        scope: ruleScope(rule.filter),
        pause: `${directions[rule.direction]} · ${frequency} · ${message}`,
        spent,
      };
    });
    this.savingWhilePausingOff = savedOff;
  }

  private acceptConfiguration(
    configuration: BreakpointRuleConfiguration,
    timeoutEdit: number,
    savedTimeout = false,
  ): void {
    if (this.configuration && configuration.revision < this.configuration.revision) {
      return;
    }
    this.configuration = configuration;
    if (timeoutEdit === this.timeoutEdit && (!this.timeoutDirty || savedTimeout)) {
      this.timeoutSeconds = String(configuration.timeoutMs / 1000);
    }
    this.timeoutDirty = Number(this.timeoutSeconds) !== configuration.timeoutMs / 1000;
  }

  async refreshRules(): Promise<boolean> {
    const revision = ++this.configurationRead;
    const timeoutEdit = this.timeoutEdit;
    try {
      const configuration = await invoke<BreakpointRuleConfiguration>("breakpoint_rules");
      if (!this.isConnected || revision !== this.configurationRead) {
        return false;
      }
      this.acceptConfiguration(configuration, timeoutEdit);
      this.rulesError = "";
      return true;
    } catch (error: unknown) {
      if (this.isConnected && revision === this.configurationRead) {
        this.rulesError = describeError(error);
      }
      return false;
    }
  }

  private async changeConfiguration(
    command: string,
    payload: Record<string, unknown>,
    savedTimeout = false,
  ): Promise<boolean> {
    if (this.rulesBusy || this.draftBusy) {
      return false;
    }
    this.rulesBusy = true;
    this.configurationRead++;
    this.rulesError = "";
    const intent = ++this.presentation;
    const timeoutEdit = this.timeoutEdit;
    try {
      const result = await invoke<BreakpointRuleUpdate>(command, payload);
      if (!this.isConnected || intent !== this.presentation) {
        return false;
      }
      this.acceptConfiguration(result, timeoutEdit, savedTimeout);
      this.$emit("breakpoint-rules-changed", result);
      return true;
    } catch (error: unknown) {
      if (this.isConnected && intent === this.presentation) {
        const failure = describeError(error);
        if (isConflict(error)) {
          await this.refreshRules();
        }
        this.rulesError = failure;
      }
      return false;
    } finally {
      this.rulesBusy = false;
    }
  }

  async togglePausing(): Promise<void> {
    await this.changeConfiguration(
      this.accepting ? "stop_pausing_breakpoints" : "resume_pausing_breakpoints",
      {},
    );
  }

  toggleRule(id: string): void {
    const current = this.configuration;
    if (current) {
      void this.changeConfiguration("save_breakpoint_rules", {
        expectedRevision: current.revision,
        rules: current.rules.map((item) =>
          item.id === id ? { ...item, enabled: !item.enabled } : item,
        ),
        timeoutMs: current.timeoutMs,
      });
    }
  }

  rearmRule(id: string): void {
    const configuration = this.configuration;
    const rule = this.savedRule(id);
    if (
      !configuration ||
      !rule?.enabled ||
      rule.mode !== "next" ||
      !this.spentRuleIds.includes(id) ||
      !this.accepting ||
      this.rulesBusy ||
      this.draftBusy
    ) {
      return;
    }
    const completion = this.rearm(id, configuration.revision);
    this.$emit("breakpoint-rearm", {
      id,
      name: rule.name,
      completion,
    } satisfies BreakpointRuleRearm);
  }

  private async rearm(id: string, expectedRevision: number): Promise<BreakpointRearm | null> {
    this.rulesBusy = true;
    this.rulesError = "";
    try {
      return await invoke<BreakpointRearm>("rearm_breakpoint_rule", { id, expectedRevision });
    } catch (error: unknown) {
      if (isConflict(error)) {
        await this.refreshRules();
      }
      if (this.isConnected) {
        this.rulesError = describeError(error);
      }
      return null;
    } finally {
      this.rulesBusy = false;
    }
  }

  changeTimeout(event: Event): void {
    this.timeoutEdit++;
    this.timeoutSeconds = (event.target as HTMLInputElement).value;
    this.timeoutDirty =
      this.configuration !== null &&
      Number(this.timeoutSeconds) !== this.configuration.timeoutMs / 1000;
  }

  async saveTimeout(event: Event): Promise<void> {
    event.preventDefault();
    const current = this.configuration;
    if (!current || !this.timeoutDirty || !this.timeoutForm.reportValidity()) {
      return;
    }
    const timeoutMs = Math.round(Number(this.timeoutSeconds) * 1000);
    if (!(timeoutMs >= 1000 && timeoutMs <= 300_000)) {
      this.rulesError = "Enter a pause limit from 1 to 300 seconds.";
      return;
    }
    await this.changeConfiguration(
      "save_breakpoint_rules",
      { expectedRevision: current.revision, rules: current.rules, timeoutMs },
      true,
    );
  }

  newRule(): void {
    void this.openDraft(initialRuleDraft());
  }

  private savedRule(id: string): BreakpointRule | undefined {
    return this.configuration?.rules.find((rule) => rule.id === id);
  }

  async editRule(id: string, fallback?: HTMLElement, fromPause = false): Promise<boolean> {
    let saved = this.savedRule(id);
    if (!saved && !this.configuration) {
      const intent = capturePresentationIntent(this);
      try {
        await this.refreshRules();
        if (!intent.current()) {
          return false;
        }
        saved = this.savedRule(id);
      } finally {
        intent.dispose();
      }
    }
    if (!saved) {
      this.rulesError = "This breakpoint rule is no longer available.";
      return false;
    }
    return this.present(saved, saved, fallback, fromPause);
  }

  openDraft(draft: BreakpointRuleDraft, fallback?: HTMLElement): Promise<boolean> {
    return this.present(draft, null, fallback);
  }

  private editableCondition(condition: BreakpointCondition, key: number): EditorCondition {
    const definition = fields[condition.field];
    const host = condition.field === "host" || condition.field === "host-subdomains";
    const comparisons: EditorCondition["comparisons"] = (
      host ? fields.host.operators : definition.operators
    ).map((value) => ({ value, label: operatorNames[value] }));
    if (host) {
      comparisons.splice(1, 0, { value: "host-subdomains", label: "domain and subdomains" });
    }
    return {
      ...condition,
      key,
      label: definition.label,
      comparison: condition.field === "host-subdomains" ? condition.field : condition.op,
      comparisons,
      named: definition.named ?? false,
      hint: definition.hint ?? "Value",
      inputMode: definition.number ? "numeric" : "text",
      issue: "",
      processLabel: "",
    };
  }

  private editableGroup(group: BreakpointFilter, level = 0, parent = -1): EditorGroup {
    const key = this.key++;
    return {
      ...group,
      key,
      level,
      parent,
      appAlternatives: false,
      matchDescription: "",
      conditions: group.conditions.map((condition) =>
        this.editableCondition(condition, this.key++),
      ),
      groups: group.groups.map((child) => this.editableGroup(child, level + 1, key)),
    };
  }

  private async present(
    rule: BreakpointRuleDraft,
    saved: BreakpointRule | null,
    fallback?: HTMLElement,
    fromPause = false,
  ): Promise<boolean> {
    if (this.session || this.dialog?.open || this.rulesBusy) {
      return false;
    }
    const presentation = ++this.presentation;
    const baseline = { ...rule, filter: this.editableGroup(rule.filter) };
    const allTraffic = Boolean(saved && !conditionsOf(saved.filter).length && !saved.filter.negate);
    const session = {
      baseline,
      saved,
      allTraffic,
      id: saved?.id ?? crypto.randomUUID(),
      returnTo: focusedElement(this.ownerDocument),
      fallback,
    };
    this.session = session;
    this.editing = Boolean(saved);
    this.ruleEditFromPause = fromPause;
    this.allTraffic = allTraffic;
    this.draftError = "";
    this.dialogPrompt = "none";
    this.pickerGroup = -1;
    this.applyDraft(baseline);
    const intent = capturePresentationIntent(this);
    try {
      await this.$whenRendered();
      if (this.presentation !== presentation || this.session !== session || !intent.current()) {
        if (this.session === session) {
          this.session = null;
          this.draft = null;
        }
        return false;
      }
      this.dialog.showModal();
      this.nameInput?.focus({ preventScroll: true });
      return true;
    } finally {
      intent.dispose();
    }
  }

  private wireRule(draft: EditorDraft, id: string): BreakpointRule {
    const { name, enabled, mode, direction, capture } = draft;
    return {
      id,
      name: name.trim(),
      enabled,
      mode,
      direction,
      capture,
      filter: this.allTraffic
        ? { mode: "all", conditions: [], groups: [] }
        : wireFilter(draft.filter),
    };
  }

  private applyDraft(draft: EditorDraft): void {
    const annotate = (group: EditorGroup): EditorGroup => ({
      ...group,
      matchDescription: `${group.negate ? "Exclude" : "Match"} ${group.mode === "all" ? "all" : "any"}`,
      appAlternatives:
        group.mode === "any" &&
        !group.negate &&
        group.conditions.some((condition) => condition.field === "executable" && !condition.negate),
      conditions: group.conditions.map((condition) => ({
        ...condition,
        processLabel:
          condition.field === "process-instance" && condition.value
            ? (this.processLabels.get(condition.value) ?? `PID ${condition.value.split(":", 1)[0]}`)
            : "",
        issue:
          fieldIssue(condition.field, draft) ||
          (condition.named && !condition.name?.trim() ? "Enter a field name." : "") ||
          (condition.inputMode === "numeric" && !/^\d+$/u.test(condition.value ?? "")
            ? "Enter a whole number."
            : "") ||
          (condition.op === "range" && !/^\d+$/u.test(condition.upper ?? "")
            ? "Enter the upper number."
            : "") ||
          (condition.field === "process-instance" && !/^\d+:\d+$/u.test(condition.value ?? "")
            ? "Choose a running local process."
            : "") ||
          (condition.op !== "present" &&
          (condition.op !== "is" || !condition.named) &&
          !condition.value
            ? "Enter a value."
            : ""),
      })),
      groups: group.groups.map(annotate),
    });
    this.draft = { ...draft, filter: annotate(draft.filter) };
    this.rootGroups = [this.draft.filter];
    this.draftIssue = !draft.name.trim()
      ? "Enter a rule name."
      : this.allTraffic
        ? ""
        : groupIssue(this.draft.filter);
    const baseline = this.session?.baseline;
    this.draftDirty = Boolean(
      baseline &&
      (this.allTraffic !== this.session?.allTraffic ||
        JSON.stringify(this.wireRule(baseline, "")) !==
          JSON.stringify(this.wireRule(this.draft, ""))),
    );
    this.draftError = "";
    this.canSave = !this.editing || this.draftDirty;
    this.preview = null;
    this.previewBusy = false;
    this.previewStatus = "";
    this.previewRead++;
  }

  updateDraft(input: EditorField, event: Event): void {
    if (this.draft) {
      this.applyDraft({ ...this.draft, [input]: (event.target as HTMLInputElement).value });
    }
  }

  changeScope(event: Event): void {
    if (this.draft) {
      this.allTraffic = (event.target as HTMLSelectElement).value === "all";
      this.pickerGroup = -1;
      this.clearProcessPicker();
      this.applyDraft(this.draft);
    }
  }

  private updateGroup(key: number, change: (group: EditorGroup) => EditorGroup): void {
    const update = (group: EditorGroup): EditorGroup =>
      group.key === key ? change(group) : { ...group, groups: group.groups.map(update) };
    if (this.draft) {
      this.applyDraft({ ...this.draft, filter: update(this.draft.filter) });
    }
  }

  setGroupMode(key: number, event: Event): void {
    const mode = (event.target as HTMLSelectElement).value as BreakpointFilter["mode"];
    this.updateGroup(key, (group) => ({ ...group, mode }));
  }

  setGroupNegation(key: number, event: Event): void {
    const negate = (event.target as HTMLInputElement).checked;
    this.updateGroup(key, (group) => ({ ...group, negate }));
  }

  private async focusEditorControl(target: string | HTMLElement): Promise<void> {
    const focus = captureFocus(this);
    const current = captureRenderScope(this, () => [
      this.session,
      this.pickerGroup,
      this.processTarget,
    ]);
    await this.$whenRendered();
    if (current() && focus() && this.dialog.open) {
      const control =
        typeof target === "string"
          ? (this.getRootNode() as ShadowRoot).getElementById(target)
          : target;
      control?.focus();
    }
  }

  addGroup(parent: number, level: number): void {
    const child = this.editableGroup(
      { mode: "any", conditions: [], groups: [] },
      level + 1,
      parent,
    );
    this.updateGroup(parent, (group) => ({ ...group, groups: [...group.groups, child] }));
    void this.focusEditorControl(`breakpoint-add-condition-${child.key}`);
  }

  removeGroup(key: number, parent: number): void {
    this.pickerGroup = -1;
    this.clearProcessPicker();
    this.updateGroup(parent, (group) => ({
      ...group,
      groups: group.groups.filter((child) => child.key !== key),
    }));
    void this.focusEditorControl(`breakpoint-add-condition-${parent}`);
  }

  openFields(group: number): void {
    this.clearProcessPicker();
    this.pickerGroup = group;
    this.fieldSearch = "";
    this.filterFields();
    void this.focusEditorControl(`breakpoint-field-search-${group}`);
  }

  searchFields(event: Event): void {
    this.fieldSearch = (event.target as HTMLInputElement).value;
    this.filterFields();
  }

  searchFieldsKey(group: number, event: KeyboardEvent): void {
    if (event.key !== "Enter" || event.isComposing) {
      return;
    }
    event.preventDefault();
    const first = this.fieldResults[0]?.fields[0];
    if (first) {
      this.addCondition(group, first.id);
    }
  }

  dialogKey(event: KeyboardEvent): void {
    if (event.defaultPrevented || event.isComposing) {
      return;
    }
    if (event.key === "Escape" && event.target instanceof Element) {
      const options = event.target.closest<HTMLDetailsElement>(
        ".breakpoint-condition-options[open], .breakpoint-group-options[open]",
      );
      if (options) {
        event.preventDefault();
        event.stopPropagation();
        options.open = false;
        options.querySelector("summary")?.focus();
      }
    } else if (
      event.key.toLowerCase() === "s" &&
      event.ctrlKey &&
      !event.altKey &&
      !event.shiftKey
    ) {
      event.stopPropagation();
      void this.saveRule(event);
    } else if (event.key === "Enter" && event.target instanceof HTMLInputElement) {
      event.preventDefault();
    }
  }

  private filterFields(): void {
    const search = this.fieldSearch.trim().toLowerCase();
    this.fieldResults = fieldGroups
      .map((label) => ({
        label,
        fields: selectableFields
          .filter((id) => {
            const field = fields[id];
            return (
              field.group === label &&
              `${label} ${field.label} ${field.searchAliases ?? ""}`.toLowerCase().includes(search)
            );
          })
          .map((id) => ({ id, label: fields[id].label })),
      }))
      .filter((group) => group.fields.length);
  }

  closeFields(group: number): void {
    this.pickerGroup = -1;
    void this.focusEditorControl(`breakpoint-add-condition-${group}`);
  }

  addCondition(group: number, field: BreakpointField): void {
    const condition = this.editableCondition({ field, op: "is", name: "", value: "" }, this.key++);
    this.pickerGroup = -1;
    this.updateGroup(group, (item) => ({ ...item, conditions: [...item.conditions, condition] }));
    if (field === "process-instance") {
      void this.openProcessPicker(group, condition.key);
    } else {
      void this.focusEditorControl(`breakpoint-condition-${condition.key}`);
    }
  }

  removeCondition(group: number, key: number): void {
    this.clearProcessPicker();
    this.updateGroup(group, (item) => ({
      ...item,
      conditions: item.conditions.filter((condition) => condition.key !== key),
    }));
    void this.focusEditorControl(`breakpoint-add-condition-${group}`);
  }

  async openProcessPicker(group: number, key: number): Promise<void> {
    const session = this.session;
    if (!session || this.draftBusy || this.dialogPrompt !== "none") {
      return;
    }
    this.pickerGroup = -1;
    const target = { group, key };
    this.processTarget = target;
    this.processSearch = "";
    this.processOptions = [];
    this.processCandidates = [];
    this.processStatus = "Loading running processes…";
    void this.focusEditorControl(`breakpoint-process-search-${key}`);
    const current = () =>
      this.isConnected && this.session === session && this.processTarget === target;
    try {
      const processes = await invoke<ProcessChoice[]>("breakpoint_running_processes");
      if (current()) {
        this.processCandidates = processes;
        this.filterProcesses();
      }
    } catch (error: unknown) {
      if (current()) {
        this.processStatus = describeError(error);
      }
    }
  }

  searchProcesses(event: Event): void {
    this.processSearch = (event.target as HTMLInputElement).value;
    if (this.processCandidates.length) {
      this.filterProcesses();
    }
  }

  private filterProcesses(): void {
    const query = this.processSearch.trim().toLowerCase();
    const matches = this.processCandidates.filter((process) =>
      `${process.name} · PID ${process.pid}`.toLowerCase().includes(query),
    );
    const limit = 40;
    this.processOptions = matches.slice(0, limit).map((process) => ({
      ...process,
      label: `${process.name} · PID ${process.pid}`,
    }));
    if (!matches.length) {
      this.processStatus = this.processCandidates.length
        ? "No matching running processes."
        : "No running local processes could be identified.";
    } else {
      this.processStatus =
        matches.length > limit
          ? `Showing ${limit} of ${matches.length} processes. Search by name or PID.`
          : `${matches.length} running ${matches.length === 1 ? "process" : "processes"}`;
    }
  }

  processSearchKey(event: KeyboardEvent): void {
    if (event.key === "Enter" && !event.isComposing) {
      event.preventDefault();
      if (this.processOptions.length === 1 && this.processOptions[0]) {
        this.selectProcess(this.processOptions[0].instance);
      }
    }
  }

  selectProcess(instance: string): void {
    const target = this.processTarget;
    const process = this.processOptions.find((candidate) => candidate.instance === instance);
    if (!target || !process || this.draftBusy || this.dialogPrompt !== "none") {
      return;
    }
    this.processLabels.set(process.instance, process.label);
    this.updateGroup(target.group, (group) => ({
      ...group,
      conditions: group.conditions.map((condition) =>
        condition.key === target.key ? { ...condition, value: process.instance } : condition,
      ),
    }));
    this.closeProcessPicker();
  }

  closeProcessPicker(): void {
    const key = this.processTarget?.key;
    this.clearProcessPicker();
    if (key !== undefined) {
      void this.focusEditorControl(`breakpoint-condition-${key}`);
    }
  }

  private clearProcessPicker(): void {
    this.processTarget = null;
    this.processOptions = [];
    this.processCandidates = [];
  }

  updateCondition(
    group: number,
    key: number,
    input: "name" | "value" | "upper" | "negate",
    event: Event,
  ): void {
    const target = event.target as HTMLInputElement;
    this.updateGroup(group, (item) => ({
      ...item,
      conditions: item.conditions.map((condition) =>
        condition.key === key
          ? { ...condition, [input]: input === "negate" ? target.checked : target.value }
          : condition,
      ),
    }));
  }

  changeComparison(group: number, key: number, event: Event): void {
    const comparison = (event.target as HTMLSelectElement).value as ConditionComparison;
    this.updateGroup(group, (item) => ({
      ...item,
      conditions: item.conditions.map((condition) => {
        if (condition.key !== key) {
          return condition;
        }
        if (comparison === "host-subdomains") {
          return this.editableCondition({ ...condition, field: "host-subdomains", op: "is" }, key);
        }
        const field = condition.field === "host-subdomains" ? "host" : condition.field;
        return this.editableCondition({ ...condition, field, op: comparison }, key);
      }),
    }));
  }

  async previewRule(): Promise<void> {
    if (!this.session || !this.draft || this.draftIssue || this.previewBusy) {
      return;
    }
    const session = this.session;
    const read = ++this.previewRead;
    const current = () => this.isConnected && this.session === session && read === this.previewRead;
    this.preview = null;
    this.previewBusy = true;
    this.previewStatus = "Checking retained traffic…";
    try {
      const preview = await invoke<BreakpointRulePreview>("preview_breakpoint_rule", {
        rule: this.wireRule(this.draft, session.id),
      });
      if (current()) {
        this.preview = preview;
        this.previewStatus =
          `${preview.matched.toLocaleString()} matching retained ${preview.matched === 1 ? "exchange" : "exchanges"}` +
          (preview.unavailable
            ? ` · ${preview.unavailable.toLocaleString()} could not be evaluated`
            : "");
      }
    } catch (error: unknown) {
      if (current()) {
        this.previewStatus = describeError(error);
      }
    } finally {
      if (current()) {
        this.previewBusy = false;
      }
    }
  }

  async saveRule(event: Event): Promise<void> {
    event.preventDefault();
    if (
      !this.session ||
      !this.draft ||
      !this.canSave ||
      this.draftBusy ||
      this.rulesBusy ||
      this.draftIssue ||
      this.dialogPrompt !== "none"
    ) {
      return;
    }
    await this.commitRule(this.session, this.wireRule(this.draft, this.session.id));
  }

  confirmRemoval(): void {
    if (this.session?.saved && !this.draftBusy && this.dialogPrompt === "none") {
      this.confirm("remove", "keep-breakpoint-rule");
    }
  }

  async removeRule(): Promise<void> {
    if (
      this.session?.saved &&
      this.dialogPrompt === "remove" &&
      !this.draftBusy &&
      !this.rulesBusy
    ) {
      await this.commitRule(this.session, null);
    }
  }

  private async commitRule(session: DraftSession, rule: BreakpointRule | null): Promise<void> {
    const current = () => this.isConnected && this.session === session;
    this.draftBusy = true;
    this.draftError = "";
    try {
      if (!this.configuration && !(await this.refreshRules())) {
        throw new Error("Breakpoint rules could not be loaded. Try saving again.");
      }
      if (!current() || !this.configuration) {
        return;
      }
      const configuration = this.configuration;
      if (session.saved) {
        const saved = configuration.rules.find((item) => item.id === session.id);
        if (!saved || JSON.stringify(saved) !== JSON.stringify(session.saved)) {
          this.draftError =
            "The saved rule changed. Copy any edits you want to keep, then reopen the rule.";
          return;
        }
      }
      this.configurationRead++;
      const timeoutEdit = this.timeoutEdit;
      const result = await invoke<BreakpointRuleUpdate>("save_breakpoint_rules", {
        expectedRevision: configuration.revision,
        rules: rule
          ? session.saved
            ? configuration.rules.map((item) => (item.id === session.id ? rule : item))
            : [...configuration.rules, rule]
          : configuration.rules.filter((item) => item.id !== session.id),
        timeoutMs: configuration.timeoutMs,
      });
      if (current()) {
        this.acceptConfiguration(result, timeoutEdit);
        this.$emit("breakpoint-rules-changed", result);
        this.finish(session, Boolean(rule));
      }
    } catch (error: unknown) {
      if (current()) {
        if (isConflict(error)) {
          await this.refreshRules();
        }
        if (current()) {
          this.draftError = describeError(error);
        }
      }
    } finally {
      this.draftBusy = false;
    }
  }

  private confirm(prompt: RulePrompt, focus: string): void {
    const current = focusedElement(this.ownerDocument);
    this.confirmationFocus = current instanceof HTMLElement ? current : null;
    this.dialogPrompt = prompt;
    this.pickerGroup = -1;
    this.clearProcessPicker();
    void this.focusEditorControl(focus);
  }

  cancel(event?: Event): void {
    event?.preventDefault();
    if (this.draftBusy || !this.session) {
      return;
    }
    if (this.pickerGroup !== -1 && event?.type === "cancel") {
      this.closeFields(this.pickerGroup);
      return;
    }
    if (this.processTarget && event?.type === "cancel") {
      this.closeProcessPicker();
      return;
    }
    if (this.dialogPrompt !== "none" && event?.type === "cancel") {
      this.keepEditing();
      return;
    }
    if (this.draftDirty) {
      this.confirm("discard", "keep-breakpoint-draft");
      return;
    }
    this.finish(this.session);
  }

  keepEditing(): void {
    const previous = this.confirmationFocus;
    const fallback =
      this.dialogPrompt === "remove" ? "remove-breakpoint-rule" : "breakpoint-rule-name";
    this.confirmationFocus = null;
    this.dialogPrompt = "none";
    void this.focusEditorControl(previous?.isConnected ? previous : fallback);
  }

  discard(): void {
    if (this.session && this.dialogPrompt === "discard" && !this.draftBusy) {
      this.finish(this.session);
    }
  }

  onDialogClose(): void {
    if (!this.dialog.open && this.session) {
      this.finish(this.session);
    }
  }

  private finish(session: DraftSession, restoreOpener = true): void {
    this.session = null;
    this.presentation++;
    this.previewRead++;
    this.pickerGroup = -1;
    this.clearProcessPicker();
    this.confirmationFocus = null;
    this.draft = null;
    if (this.dialog.open) {
      this.dialog.close();
    }
    const visible = (element: Element | null | undefined): element is HTMLElement =>
      element instanceof HTMLElement &&
      element.isConnected &&
      !!element.getClientRects().length &&
      !element.matches(":disabled");
    const focus =
      restoreOpener && visible(session.returnTo)
        ? session.returnTo
        : visible(session.fallback)
          ? session.fallback
          : this.newRuleButton;
    focus?.focus({ preventScroll: true });
  }
}

function isConflict(error: unknown): boolean {
  return (
    typeof error === "object" &&
    error !== null &&
    "category" in error &&
    error.category === "conflict"
  );
}

BreakpointRulesElement.define("breakpoint-rules");
