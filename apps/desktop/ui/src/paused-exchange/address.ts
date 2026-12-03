import type { BreakpointPauseSummary } from "../models.js";

/** Build the compact label and preserve the captured authority in the full URL. */
export function breakpointAddress(
  target: Pick<
    BreakpointPauseSummary,
    "method" | "scheme" | "host" | "port" | "authority" | "pathAndQuery"
  >,
): { label: string; url: string; destination: string; authority: string } {
  const { method, scheme, host, port, pathAndQuery } = target;
  const hostname = host.includes(":") && !host.startsWith("[") ? `[${host}]` : host;
  const defaultPort = scheme === "https" ? 443 : scheme === "http" ? 80 : null;
  const labelAuthority = port === defaultPort ? hostname : `${hostname}:${port}`;
  const origin = `${scheme}://${target.authority ?? labelAuthority}`;
  const asterisk = pathAndQuery === "*";
  return {
    authority: labelAuthority,
    label: `${method} ${labelAuthority}${asterisk ? " *" : pathAndQuery}`,
    // The asterisk-form addresses the server as a whole and has no URL path.
    url: asterisk ? origin : origin + pathAndQuery,
    destination: `${scheme}://${hostname}:${port}`,
  };
}
