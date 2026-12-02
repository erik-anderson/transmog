export type BreakpointField =
  | "executable"
  | "process-instance"
  | "client-ip"
  | "scheme"
  | "host"
  | "host-subdomains"
  | "port"
  | "http-version"
  | "method"
  | "url"
  | "path"
  | "path-and-query"
  | "query"
  | "request-header"
  | "request-cookie"
  | "request-content-type"
  | "fetch-destination"
  | "status"
  | "status-class"
  | "response-header"
  | "response-cookie"
  | "response-content-type"
  | "body-size"
  | "body-text"
  | "graphql-operation"
  | "traffic-unavailable";

export type BreakpointOperator =
  "is" | "contains" | "wildcard" | "regex" | "present" | "greater-than" | "less-than" | "range";

export interface BreakpointCondition {
  field: BreakpointField;
  op: BreakpointOperator;
  name?: string;
  value?: string;
  upper?: string;
  negate?: boolean;
}

export interface BreakpointFilter {
  mode: "all" | "any";
  conditions: BreakpointCondition[];
  groups: BreakpointFilter[];
  negate?: boolean;
}

export interface BreakpointRule {
  id: string;
  name: string;
  enabled: boolean;
  mode: "next" | "every";
  direction: "request" | "response" | "both";
  capture: "head" | "message";
  filter: BreakpointFilter;
}

export type BreakpointRuleDraft = Omit<BreakpointRule, "id">;

export interface BreakpointRuleConfiguration {
  revision: number;
  rules: BreakpointRule[];
  timeoutMs: number;
}

export interface BreakpointRulePreview {
  matched: number;
  unavailable: number;
  examples: { method: string; url: string }[];
}

export const operatorNames: Record<BreakpointOperator, string> = {
  is: "is",
  contains: "contains",
  wildcard: "matches wildcard",
  regex: "matches regex",
  present: "is present",
  "greater-than": "is greater than",
  "less-than": "is less than",
  range: "is between",
};

const text: BreakpointOperator[] = ["is", "contains", "wildcard", "regex"];
const named = [...text, "present"] as BreakpointOperator[];
const number: BreakpointOperator[] = ["is", "greater-than", "less-than", "range"];
const exact: BreakpointOperator[] = ["is"];

type FieldGroup = "Caller" | "Request" | "Response" | "Body";
interface FieldDefinition {
  label: string;
  group: FieldGroup;
  operators: BreakpointOperator[];
  searchAliases?: string;
  hint?: string;
  named?: boolean;
  number?: boolean;
}

export const fields: Record<BreakpointField, FieldDefinition> = {
  executable: {
    label: "Local app",
    group: "Caller",
    operators: text,
    searchAliases: "application executable",
  },
  "process-instance": {
    label: "Running process instance",
    group: "Caller",
    operators: exact,
  },
  "client-ip": { label: "Client IP", group: "Caller", operators: text },
  scheme: { label: "Scheme", group: "Caller", operators: exact },
  host: { label: "Host", group: "Caller", operators: text },
  "host-subdomains": { label: "Host or subdomain", group: "Caller", operators: exact },
  port: { label: "Port", group: "Caller", operators: number, number: true },
  "http-version": { label: "HTTP version", group: "Caller", operators: exact, hint: "HTTP/2" },
  method: { label: "Method", group: "Request", operators: text, hint: "GET" },
  url: { label: "Full URL", group: "Request", operators: text },
  path: { label: "Path", group: "Request", operators: text },
  "path-and-query": { label: "Path and query", group: "Request", operators: text },
  query: { label: "Query parameter", group: "Request", operators: named, named: true },
  "request-header": { label: "Request header", group: "Request", operators: named, named: true },
  "request-cookie": { label: "Request cookie", group: "Request", operators: named, named: true },
  "request-content-type": {
    label: "Request content type",
    group: "Request",
    operators: text,
    hint: "application/json",
  },
  "fetch-destination": { label: "Fetch destination", group: "Request", operators: text },
  status: { label: "Status", group: "Response", operators: number, number: true, hint: "503" },
  "status-class": { label: "Status class", group: "Response", operators: exact, hint: "5xx" },
  "response-header": { label: "Response header", group: "Response", operators: named, named: true },
  "response-cookie": { label: "Response cookie", group: "Response", operators: named, named: true },
  "response-content-type": {
    label: "Response content type",
    group: "Response",
    operators: text,
    hint: "application/json",
  },
  "body-size": { label: "Body size in bytes", group: "Body", operators: number, number: true },
  "body-text": { label: "Decoded body text", group: "Body", operators: text },
  "graphql-operation": { label: "GraphQL operation", group: "Body", operators: text },
  "traffic-unavailable": { label: "Traffic condition", group: "Request", operators: exact },
};

export function initialRuleDraft(): BreakpointRuleDraft {
  return {
    name: "",
    enabled: true,
    mode: "next",
    direction: "request",
    capture: "head",
    filter: { mode: "all", conditions: [], groups: [] },
  };
}

export function suggestedRuleName(name: string): string {
  const encoder = new TextEncoder();
  const limit = 200;
  if (encoder.encode(name).length <= limit) {
    return name;
  }
  const ending = "…";
  const { read } = encoder.encodeInto(name, new Uint8Array(limit - encoder.encode(ending).length));
  return name.slice(0, read).trimEnd() + ending;
}

export function conditionsOf(filter: BreakpointFilter): BreakpointCondition[] {
  return filter.conditions.concat(filter.groups.flatMap(conditionsOf));
}

export function fieldIssue(field: BreakpointField, rule: BreakpointRuleDraft): string {
  const { group } = fields[field];
  if (field === "traffic-unavailable") {
    return "This Traffic condition cannot be evaluated by a live breakpoint. Replace or remove it to save.";
  }
  if (group === "Response" && rule.direction !== "response") {
    return "Choose a response stop to use this condition.";
  }
  if (
    field === "graphql-operation" &&
    rule.direction !== "request" &&
    !(rule.direction === "both" && rule.mode === "next")
  ) {
    return "GraphQL operation matches the request. Choose Request, or Request and its response with Next match.";
  }
  if (group === "Body" && rule.capture !== "message") {
    return "Choose Headers and body to use this condition.";
  }
  return "";
}

export function breakpointFromProcessInstance(
  name: string | null,
  instance: string,
): BreakpointRuleDraft {
  const draft = initialRuleDraft();
  draft.name = suggestedRuleName(`${name ?? "Local process"} · PID ${instance.split(":", 1)[0]}`);
  draft.filter.conditions = [{ field: "process-instance", op: "is", value: instance }];
  return draft;
}

function shortValue(value: string | undefined): string {
  if (!value) {
    return "(empty)";
  }
  return value.length <= 40 ? value : `${value.slice(0, 39)}…`;
}

function conditionSummary({ field, op, name, value, upper, negate }: BreakpointCondition): string {
  if (field === "traffic-unavailable") {
    return "unavailable Traffic condition";
  }
  const label = fields[field].label.toLowerCase();
  const subject = name ? `${label} ${shortValue(name)}` : label;
  const comparison = op === "range" && value === upper ? "is" : operatorNames[op];
  const lower =
    field === "process-instance" && value ? `PID ${value.split(":", 1)[0]}` : shortValue(value);
  const operand = op === "present" ? "" : ` ${lower}`;
  const rangeEnd = op === "range" && value !== upper ? ` and ${shortValue(upper)}` : "";
  const sentence = `${subject} ${comparison}${operand}${rangeEnd}`;
  return negate ? `exclude (${sentence})` : sentence;
}

function filterSummary(filter: BreakpointFilter, remaining: { conditions: number }): string {
  const parts: string[] = [];
  for (const condition of filter.conditions) {
    if (remaining.conditions > 0) {
      parts.push(conditionSummary(condition));
      remaining.conditions--;
    }
  }
  for (const group of filter.groups) {
    if (remaining.conditions > 0 && conditionsOf(group).length) {
      const summary = filterSummary(group, remaining);
      parts.push(group.negate ? summary : `(${summary})`);
    }
  }
  const summary = parts.join(filter.mode === "all" ? " and " : " or ");
  return filter.negate ? `exclude (${summary})` : summary;
}

export function ruleSummary(rule: BreakpointRuleDraft, allTraffic = true): string {
  const count = conditionsOf(rule.filter).length;
  if (!allTraffic && !count) {
    return "Choose which traffic to pause.";
  }
  const timing = rule.mode === "next" ? "the next" : "every";
  const direction = rule.direction === "both" ? "request and its response" : rule.direction;
  if (!count) {
    return `Pause ${timing} ${direction} for all traffic.`;
  }
  const max = 3;
  const scope = filterSummary(rule.filter, { conditions: max });
  const more =
    count > max ? ` · ${count - max} more ${count - max === 1 ? "condition" : "conditions"}` : "";
  return `Pause ${timing} ${direction} when ${scope}${more}.`;
}
