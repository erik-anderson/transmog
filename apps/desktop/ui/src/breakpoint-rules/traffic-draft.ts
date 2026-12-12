import type {
  SessionSummary,
  TrafficDimension,
  TrafficFilterGroup,
  TrafficFilterValue,
  TrafficQuery,
} from "../models.js";
import { canonicalFilterValue, filterDimensions } from "../traffic-filters.js";
import {
  fields,
  initialRuleDraft,
  suggestedRuleName,
  type BreakpointCondition,
  type BreakpointField,
  type BreakpointFilter,
  type BreakpointRuleDraft,
} from "./rule-model.js";

const trafficFields: Partial<Record<TrafficDimension, BreakpointField>> = {
  method: "method",
  process: "executable",
  host: "host",
  path: "path-and-query",
  url: "url",
  protocol: "http-version",
  status: "status",
  "content-type": "response-content-type",
  "fetch-destination": "fetch-destination",
};

function unsupported(value: string): BreakpointCondition {
  return { field: "traffic-unavailable", op: "is", value };
}

function dimensionLabel(dimension: TrafficDimension): string {
  return filterDimensions.find(({ id }) => id === dimension)?.label ?? dimension;
}

function textCondition(
  dimension: TrafficDimension,
  value: string,
  op: "is" | "contains",
): BreakpointCondition {
  const field = trafficFields[dimension];
  if (
    !field ||
    !fields[field].operators.includes(op) ||
    (field === "executable" && ["local-unknown", "remote", "local-process"].includes(value)) ||
    !value
  ) {
    return unsupported(`${dimensionLabel(dimension)} ${op} “${value}”`);
  }
  if (field === "url" || field === "path-and-query") {
    const literal = value.replace(/[.*+?^${}()|[\]\\]/gu, "\\$&");
    return { field, op: "regex", value: op === "is" ? `(?i)\\A${literal}\\z` : `(?i)${literal}` };
  }
  return { field, op, value };
}

function term(dimension: TrafficDimension, input: TrafficFilterValue): BreakpointCondition {
  if (input.kind === "unavailable" || input.kind === "other") {
    return unsupported(`${dimensionLabel(dimension)} is ${input.kind}`);
  }
  if (input.kind === "host-subdomains" && dimension === "host") {
    return { field: "host-subdomains", op: "is", value: input.value };
  }
  if (input.kind === "status-family" && dimension === "status") {
    return { field: "status-class", op: "is", value: `${input.value}xx` };
  }
  const value = canonicalFilterValue(dimension, input);
  return textCondition(dimension, "value" in value ? String(value.value) : "", "is");
}

function group(
  mode: BreakpointFilter["mode"],
  conditions: BreakpointCondition[],
): BreakpointFilter {
  return { mode, conditions, groups: [] };
}

function trafficGroups({ dimension, values, savedValues, selectionMode }: TrafficFilterGroup) {
  const picked = values.map((value) => term(dimension, value));
  const saved = (savedValues ?? []).map((value) => term(dimension, value));
  switch (selectionMode) {
    case "both":
      return [picked, saved].filter((terms) => terms.length).map((terms) => group("any", terms));
    case "ignore-saved":
      return picked.length ? [group("any", picked)] : [];
    default:
      return picked.length || saved.length ? [group("any", picked.concat(saved))] : [];
  }
}

function requirement({
  column,
  operator,
  value,
}: TrafficQuery["filters"][number]): BreakpointCondition {
  switch (operator) {
    case "equals":
      return column === "host" || column === "protocol"
        ? term(column, { kind: "text", value })
        : textCondition(column, value, "is");
    case "contains":
      return column === "status"
        ? unsupported(`Status contains “${value}”`)
        : textCondition(column, value, "contains");
    case "minimum":
    case "maximum": {
      if (column === "status" && /^\d+$/u.test(value)) {
        const minimum = operator === "minimum" ? Math.max(100, Number(value)) : 100;
        const maximum = operator === "maximum" ? Math.min(999, Number(value)) : 999;
        if (minimum <= maximum) {
          return { field: "status", op: "range", value: String(minimum), upper: String(maximum) };
        }
      }
      return unsupported(
        `${dimensionLabel(column)} ${operator === "minimum" ? "at least" : "at most"} ${value}`,
      );
    }
  }
}

export function breakpointFromTrafficFilter(query: TrafficQuery): BreakpointRuleDraft {
  const draft = initialRuleDraft();
  draft.name = "Traffic filter";
  draft.filter.conditions = query.filters.map(requirement);
  draft.filter.groups = query.filterGroups.flatMap(trafficGroups);
  if (query.fetchDestinations.length) {
    draft.filter.groups.push(
      group(
        "any",
        query.fetchDestinations.map((value) => term("fetch-destination", { kind: "text", value })),
      ),
    );
  }
  for (const extension of query.extensionFilters) {
    if (extension.values.length) {
      draft.filter.groups.push(
        group(
          "any",
          extension.values.map((value) => term(`extension:${extension.column}`, value)),
        ),
      );
    }
  }
  if (query.search) {
    draft.filter.conditions.push(unsupported(`Traffic search “${query.search}”`));
  }
  if (query.searchResultId) {
    draft.filter.conditions.push(unsupported("Search contents results"));
  }
  if (query.headerSearch) {
    const { column } = query.headerSearch;
    draft.filter.conditions.push(
      unsupported(`Traffic search in ${column.side} header ${column.name}`),
    );
  }
  if (query.incidentWindow) {
    draft.filter.conditions.push(unsupported("Incident time window"));
  }
  if (
    draft.filter.conditions
      .concat(draft.filter.groups.flatMap((group) => group.conditions))
      .some(({ field }) => fields[field].group === "Response")
  ) {
    draft.direction = "response";
  }
  return draft;
}

export function breakpointFromTrafficRow(row: SessionSummary, app: boolean): BreakpointRuleDraft {
  const draft = initialRuleDraft();
  if (app) {
    draft.name = suggestedRuleName(row.caller.processName ?? "Traffic from this app");
    draft.filter.groups = [
      group("any", [
        row.caller.kind === "local-process" && row.caller.processName
          ? { field: "executable", op: "is", value: row.caller.processName }
          : unsupported("The local app could not be identified"),
      ]),
    ];
  } else {
    const method = row.clientMethod === undefined ? row.method : row.clientMethod;
    draft.name = suggestedRuleName(`${method || "Request"} ${row.host}`);
    draft.filter.conditions = row.opaqueConnect
      ? [unsupported("This CONNECT tunnel bypassed HTTP inspection and cannot pause.")]
      : [
          method && method !== "—"
            ? { field: "method", op: "is", value: method }
            : unsupported("The request method is unavailable"),
          row.path === "*"
            ? unsupported("This request uses an asterisk target and has no URL path.")
            : row.urlTruncated
              ? unsupported("The shortened URL cannot be used as an exact match.")
              : row.url && row.url !== "Unavailable"
                ? { field: "url", op: "is", value: row.url }
                : unsupported("The request URL is unavailable"),
        ];
  }
  return draft;
}
