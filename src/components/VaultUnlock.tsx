import { type FormEvent, useState } from "react";
import { colors, input, primaryBtn } from "./styles";

type Props = {
  exists: boolean;
  error: string | null;
  onUnlock: (password: string) => Promise<void>;
};

export function VaultUnlock({ exists, error, onUnlock }: Props) {
  const [pw, setPw] = useState("");
  const [confirm, setConfirm] = useState("");
  const [busy, setBusy] = useState(false);

  // Creating a vault asks for the password twice. It is typed blind and there is no way to
  // recover or change it afterwards: one mistyped character would seal every connection saved
  // from then on behind a password nobody knows.
  const mismatch = !exists && confirm.length > 0 && pw !== confirm;
  const ready = pw.length > 0 && (exists || pw === confirm);

  async function submit(e: FormEvent) {
    e.preventDefault();
    if (!ready) return;
    setBusy(true);
    try {
      await onUnlock(pw);
    } catch {
      // erro exibido via prop `error`
    } finally {
      setBusy(false);
    }
  }

  return (
    <div
      style={{
        height: "100vh",
        display: "grid",
        placeItems: "center",
        background: colors.bg,
        color: colors.text,
        fontFamily: "system-ui, sans-serif",
      }}
    >
      <form onSubmit={submit} style={{ width: 320, display: "flex", flexDirection: "column", gap: 12, alignItems: "stretch" }}>
        <div style={{ display: "flex", flexDirection: "column", alignItems: "center", gap: 10, marginBottom: 4 }}>
          <img src="/remota-logo.svg" alt="Remota" width={84} height={84} style={{ borderRadius: 18 }} />
          <h1 style={{ margin: 0, fontSize: 24, fontWeight: 700, letterSpacing: 0.5 }}>Remota</h1>
        </div>
        <p style={{ margin: 0, color: colors.dim, fontSize: 13, lineHeight: 1.4, textAlign: "center" }}>
          {exists
            ? "Vault found. Enter your master password to unlock."
            : "First run — set the master password that will encrypt your connections."}
        </p>
        <input
          type="password"
          autoFocus
          value={pw}
          onChange={(e) => setPw(e.target.value)}
          placeholder={exists ? "Master password" : "New master password"}
          style={input}
        />
        {!exists && (
          <input
            type="password"
            value={confirm}
            onChange={(e) => setConfirm(e.target.value)}
            placeholder="Confirm master password"
            style={input}
          />
        )}
        {mismatch && <div style={{ color: colors.danger, fontSize: 12 }}>The passwords do not match.</div>}
        <button type="submit" disabled={busy || !ready} style={{ ...primaryBtn, opacity: busy || !ready ? 0.6 : 1 }}>
          {busy ? "…" : exists ? "Unlock" : "Create vault"}
        </button>
        {error && <div style={{ color: colors.danger, fontSize: 12 }}>{error}</div>}
      </form>
    </div>
  );
}
