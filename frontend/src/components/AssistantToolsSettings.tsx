'use client';

import { useEffect, useMemo, useState } from 'react';
import { invoke } from '@tauri-apps/api/core';
import { ChevronRight, Loader2, RefreshCw, ShieldCheck } from 'lucide-react';
import { toast } from 'sonner';
import { Button } from '@/components/ui/button';

/** See src-tauri/src/claude_cli.rs */
interface McpServer {
  name: string;
  key: string;
  status: string;
  tools: string[];
}

interface ToolCatalog {
  servers: McpServer[];
  enabled: string[];
  discovered_at: string | null;
}

const EMPTY: ToolCatalog = { servers: [], enabled: [], discovered_at: null };

const shortName = (tool: string) => tool.split('__').pop() ?? tool;

/**
 * Which tools from the user's MCP servers and Claude connectors the assistant and the meeting notes may
 * use. The list comes from the user's own Claude Code; nothing about any server is built in.
 */
export function AssistantToolsSettings() {
  const [catalog, setCatalog] = useState<ToolCatalog>(EMPTY);
  const [discovering, setDiscovering] = useState(false);
  const [open, setOpen] = useState<Record<string, boolean>>({});

  useEffect(() => {
    invoke<ToolCatalog>('get_assistant_tools').then(setCatalog).catch(error => console.error(error));
  }, []);

  const enabled = useMemo(() => new Set(catalog.enabled), [catalog.enabled]);
  const toolCount = catalog.servers.reduce((sum, s) => sum + s.tools.length, 0);

  const discover = async () => {
    setDiscovering(true);
    try {
      setCatalog(await invoke<ToolCatalog>('discover_assistant_tools'));
    } catch (error) {
      toast.error('Could not list your tools', { description: String(error) });
    } finally {
      setDiscovering(false);
    }
  };

  const save = async (next: string[]) => {
    try {
      setCatalog(await invoke<ToolCatalog>('set_assistant_tools', { enabled: next }));
    } catch (error) {
      toast.error('Could not save the tools', { description: String(error) });
    }
  };

  const toggleTool = (tool: string) =>
    save(enabled.has(tool) ? catalog.enabled.filter(t => t !== tool) : [...catalog.enabled, tool]);

  const toggleServer = (server: McpServer, on: boolean) => {
    const others = catalog.enabled.filter(t => !server.tools.includes(t));
    save(on ? [...others, ...server.tools] : others);
  };

  return (
    <div className="space-y-6">
      <div className="flex flex-wrap items-start justify-between gap-4">
        <div className="min-w-0 flex-1 space-y-1">
          <h2 className="text-lg font-semibold">Assistant tools</h2>
          <p className="text-sm text-muted-foreground">
            Which tools from your MCP servers and Claude connectors the assistant and the meeting notes can use. Only checked
            tools are passed to Claude.
          </p>
        </div>
        <Button variant="outline" size="sm" onClick={discover} disabled={discovering}>
          {discovering ? <Loader2 className="mr-2 h-4 w-4 animate-spin" /> : <RefreshCw className="mr-2 h-4 w-4" />}
          {discovering ? 'Asking Claude Code…' : 'Refresh tools'}
        </Button>
      </div>

      <p className="rounded-lg border border-border bg-muted/50 px-4 py-3 text-sm text-muted-foreground">
        {catalog.discovered_at
          ? `Found ${catalog.servers.length} servers and ${toolCount} tools · ${new Date(catalog.discovered_at).toLocaleString()}. `
          : 'Your tools have not been listed yet: press Refresh tools (it takes about 15 seconds and spends no usage). '}
        Tools that look like reads (get, list, search, read) start checked the first time; tools that show up later start
        unchecked.
      </p>

      <div className="space-y-3">
        {catalog.servers.map(server => {
          const picked = server.tools.filter(t => enabled.has(t)).length;
          const isOpen = open[server.key] ?? false;
          const usable = server.tools.length > 0;
          return (
            <section key={server.key} className="overflow-hidden rounded-lg border border-border">
              <div className="flex flex-wrap items-center gap-3 px-4 py-3">
                <button
                  type="button"
                  onClick={() => setOpen({ ...open, [server.key]: !isOpen })}
                  disabled={!usable}
                  aria-expanded={isOpen}
                  className="flex min-w-0 flex-1 items-center gap-2 text-left text-sm font-medium disabled:cursor-default"
                >
                  <ChevronRight size={14} className={`flex-shrink-0 text-muted-foreground transition-transform ${isOpen ? 'rotate-90' : ''}`} />
                  <span className="truncate">{server.name}</span>
                </button>
                <span className="text-xs text-muted-foreground">
                  {usable ? `${picked} of ${server.tools.length} checked` : server.status === 'needs-auth' ? 'needs sign-in in Claude Code' : server.status}
                </span>
                {usable && (
                  <div className="flex gap-2 text-xs">
                    <button type="button" className="text-muted-foreground hover:text-foreground" onClick={() => toggleServer(server, true)}>All</button>
                    <button type="button" className="text-muted-foreground hover:text-foreground" onClick={() => toggleServer(server, false)}>None</button>
                  </div>
                )}
              </div>
              {isOpen && (
                <div className="border-t border-border">
                  {server.tools.map(tool => (
                    <label key={tool} className="flex items-center gap-3 border-t border-border/60 px-4 py-2 pl-10 text-sm first:border-t-0">
                      <input type="checkbox" checked={enabled.has(tool)} onChange={() => toggleTool(tool)} className="h-4 w-4" />
                      <span className="font-mono text-xs">{shortName(tool)}</span>
                    </label>
                  ))}
                </div>
              )}
            </section>
          );
        })}
      </div>

      <div className="flex gap-3 rounded-lg border border-border bg-muted/50 px-4 py-3">
        <ShieldCheck className="mt-0.5 h-4 w-4 flex-shrink-0 text-muted-foreground" />
        <p className="text-sm text-muted-foreground">
          Only check tools that read. Anyone in a meeting can talk to the assistant, so a tool that writes (create, edit,
          close) could be triggered by them. With any tool checked, the assistant can only open a few web pages, so it can't
          send what it reads elsewhere. What Claude reads with these tools is sent to Anthropic.
        </p>
      </div>
    </div>
  );
}
