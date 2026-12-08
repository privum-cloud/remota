/**
 * The Host field may carry the port, as most RDP/VNC clients accept: `myhost:3390` or
 * `[::1]:3390`. Splits it off so the name that reaches the resolver is only the name.
 *
 * A bare IPv6 literal (`fe80::1`, two or more colons, no brackets) is left untouched, and so is
 * anything whose tail is not a valid port — the connection then fails with the resolver's own
 * message instead of silently dialling somewhere else.
 */
export function splitHostField(raw: string): { host: string; port?: number } {
  const host = raw.trim();
  const m = /^\[([^\]]+)\](?::(\d{1,5}))?$/.exec(host) ?? /^([^:\s]+):(\d{1,5})$/.exec(host);
  if (!m) return { host };
  if (m[2] === undefined) return { host: m[1] };
  const port = Number(m[2]);
  return port >= 1 && port <= 65535 ? { host: m[1], port } : { host };
}
