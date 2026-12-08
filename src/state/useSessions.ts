import { useCallback, useRef, useState } from "react";
import { invoke } from "@tauri-apps/api/core";
import type { Gateway, Protocol, Relay } from "../lib/vaultApi";
import { splitHostField } from "../lib/hostField";

type SessionInfo = { wsUrl: string; kind: string };

export interface SessionTab {
  id: string; // id único da aba (≠ id da conexão; permite múltiplas abas da mesma conexão)
  connId?: string; // id da conexão de origem (para o duplo-clique voltar à aba já aberta)
  dead?: boolean; // sessão terminada/caiu (indicador vermelho na aba)
  title: string;
  protocol: Protocol;
  target: string; // host:port
  username?: string; // guardado p/ reconnect (gateway re-autentica SSH)
  password?: string;
  keyPath?: string; // chave privada SSH (path), guardado p/ reconnect
  domain?: string; // domínio (RDP/NLA), usado pelo renderizador
  gateway?: Gateway; // jump host (SSH ProxyJump), guardado p/ reconnect
  relay?: Relay; // relay self-hosted (NAT traversal), guardado p/ reconnect
  wsUrl: string;
  epoch: number; // incrementa no reconnect para forçar remount do renderizador
  error?: string;
}

export interface OpenOpts {
  title: string;
  protocol: Protocol;
  host: string;
  port?: number;
  username?: string;
  password?: string;
  keyPath?: string;
  domain?: string;
  gateway?: Gateway;
  relay?: Relay;
  connId?: string;
}

const DEFAULT_PORT: Record<Protocol, number> = { ssh: 22, rdp: 3389, vnc: 5900, telnet: 23 };

/** `host:port`, bracketing an IPv6 literal (`::1` → `[::1]:22`) so the port stays unambiguous. */
function hostPort(host: string, port: number): string {
  return host.includes(":") && !host.startsWith("[") ? `[${host}]:${port}` : `${host}:${port}`;
}

async function openGateway(
  target: string,
  protocol: Protocol,
  username?: string,
  password?: string,
  keyPath?: string,
  gateway?: Gateway,
  relay?: Relay,
): Promise<{ wsUrl: string; error?: string }> {
  try {
    // SSH: o gateway usa user/pass ou chave (russh) + gateway (jump host) OU relay (NAT); VNC/raw ignoram.
    const info = await invoke<SessionInfo>("open_session", {
      target,
      kind: protocol,
      username,
      password,
      keyPath,
      gateway,
      relay,
    });
    return { wsUrl: info.wsUrl };
  } catch (e) {
    return { wsUrl: "", error: String(e) };
  }
}

export function useSessions() {
  const [tabs, setTabs] = useState<SessionTab[]>([]);
  const tabsRef = useRef<SessionTab[]>([]);
  tabsRef.current = tabs;

  const openSession = useCallback(async (opts: OpenOpts): Promise<string> => {
    // A port typed into the Host field (`host:3390`) is honoured; the Port field wins when both are set.
    const typed = splitHostField(opts.host);
    const port = opts.port ?? typed.port ?? DEFAULT_PORT[opts.protocol];
    const target = hostPort(typed.host, port);
    const id = crypto.randomUUID();
    const { wsUrl, error } = await openGateway(target, opts.protocol, opts.username, opts.password, opts.keyPath, opts.gateway, opts.relay);
    setTabs((t) => [
      ...t,
      {
        id,
        connId: opts.connId,
        title: opts.title,
        protocol: opts.protocol,
        target,
        username: opts.username,
        password: opts.password,
        keyPath: opts.keyPath,
        domain: opts.domain,
        gateway: opts.gateway,
        relay: opts.relay,
        wsUrl,
        epoch: 0,
        error,
      },
    ]);
    return id;
  }, []);

  const closeSession = useCallback((id: string) => {
    setTabs((t) => t.filter((x) => x.id !== id));
  }, []);

  const reconnect = useCallback(async (id: string) => {
    const tab = tabsRef.current.find((x) => x.id === id);
    if (!tab) return;
    const { wsUrl, error } = await openGateway(tab.target, tab.protocol, tab.username, tab.password, tab.keyPath, tab.gateway, tab.relay);
    setTabs((t) => t.map((x) => (x.id === id ? { ...x, wsUrl, error, dead: false, epoch: x.epoch + 1 } : x)));
  }, []);

  /** Marca a sessão como terminada/caída (indicador vermelho). Chamado quando o WS fecha. */
  const markDead = useCallback((id: string) => {
    setTabs((t) => t.map((x) => (x.id === id ? { ...x, dead: true } : x)));
  }, []);

  const duplicate = useCallback(
    async (id: string): Promise<string | null> => {
      const tab = tabsRef.current.find((x) => x.id === id);
      if (!tab) return null;
      const i = tab.target.lastIndexOf(":");
      return openSession({
        title: `${tab.title} (cópia)`,
        protocol: tab.protocol,
        host: tab.target.slice(0, i),
        port: Number(tab.target.slice(i + 1)),
        username: tab.username,
        password: tab.password,
        keyPath: tab.keyPath,
        domain: tab.domain,
        gateway: tab.gateway,
        relay: tab.relay,
      });
    },
    [openSession],
  );

  return { tabs, openSession, closeSession, reconnect, duplicate, markDead };
}
