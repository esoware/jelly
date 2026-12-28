import { useQuery } from "@tanstack/react-query"
import { useState } from "react"

import type { ProxySetting, SystemRoute } from "@/ipc/bindings.gen.ts"
import { appQueries } from "@/query/app.ts"
import { Button } from "@/ui/button.tsx"
import { Callout } from "@/ui/callout.tsx"
import { Field } from "@/ui/field.tsx"
import { Input } from "@/ui/input.tsx"
import { SectionHeader } from "@/ui/section-header.tsx"
import { Select, SelectItem, SelectPopup, SelectTrigger } from "@/ui/select.tsx"

type ProxyRoute = "direct" | ProxySetting["kind"]

const ROUTES: readonly ProxyRoute[] = ["direct", "system", "tor", "socks5h", "http"]

const ROUTE_LABELS: Record<ProxyRoute, string> = {
    direct: "Direct",
    system: "System proxy",
    tor: "Tor",
    socks5h: "SOCKS5",
    http: "HTTP proxy",
}

const BROWSER_NOTE = "Explorer links open in your browser, which uses its own connection."

const ROUTE_HINTS: Record<ProxyRoute, string> = {
    direct: "Connect without a proxy.",
    system: "Use your system's proxy settings.",
    tor: `Each network, the prices, and the token search get a separate Tor circuit. Tor Browser listens on 127.0.0.1:9150. ${BROWSER_NOTE}`,
    socks5h: `The proxy resolves hostnames. ${BROWSER_NOTE}`,
    http: `Use an HTTP CONNECT proxy, including for Electrum. ${BROWSER_NOTE}`,
}

const ROUTE_PLACEHOLDERS: Record<ProxyRoute, string> = {
    direct: "",
    system: "",
    tor: "127.0.0.1:9050",
    socks5h: "socks5h://127.0.0.1:9050",
    http: "http://127.0.0.1:8080",
}

function describeSystemRoute({ tls, plaintext }: SystemRoute): string | null {
    if (tls === "unreadable" || plaintext === "unreadable") {
        return "Your system uses a proxy script or an address Jelly cannot read, so nothing connects. Enter the proxy here instead."
    }
    if (tls === "direct" && plaintext === "direct") {
        return "Your system names no proxy that Jelly can read, so it connects directly."
    }
    if (tls === "direct") {
        return "Your system names a proxy for unencrypted connections only. Everything else connects directly."
    }
    if (plaintext === "direct") {
        return "Your system names a proxy for encrypted connections only. Unencrypted ones connect directly."
    }
    return null
}

function SystemRouteNote() {
    const route = useQuery(appQueries.systemRoute())
    const note = route.data === undefined ? null : describeSystemRoute(route.data)
    return note === null ? null : <p className="text-caption text-warn">{note}</p>
}

interface ProxyDraft {
    route: ProxyRoute
    url: string
}

function draftOf(proxy: ProxySetting | null): ProxyDraft {
    if (proxy === null) {
        return { route: "direct", url: "" }
    }
    if (proxy.kind === "system") {
        return { route: "system", url: "" }
    }
    return { route: proxy.kind, url: proxy.url }
}

function settingOf(draft: ProxyDraft): ProxySetting | null {
    switch (draft.route) {
        case "direct": {
            return null
        }
        case "system": {
            return { kind: "system" }
        }
        case "tor": {
            return { kind: "tor", url: draft.url.trim() }
        }
        case "socks5h": {
            return { kind: "socks5h", url: draft.url.trim() }
        }
        case "http": {
            return { kind: "http", url: draft.url.trim() }
        }
    }
}

function hasUrl(route: ProxyRoute): boolean {
    return route === "tor" || route === "socks5h" || route === "http"
}

interface ProxyEditorProps {
    proxy: ProxySetting | null
    onSave: (proxy: ProxySetting | null) => void
    isPending: boolean
}

export function ProxyEditor({ proxy, onSave, isPending }: ProxyEditorProps) {
    const stored = draftOf(proxy)
    const [draft, setDraft] = useState(stored)
    const isMissing = hasUrl(draft.route) && draft.url.trim() === ""
    const isUnchanged = draft.route === stored.route && draft.url.trim() === stored.url.trim()

    return (
        <form
            className="space-y-3"
            onSubmit={(e) => {
                e.preventDefault()
                onSave(settingOf(draft))
            }}
        >
            <SectionHeader
                level="subsection"
                title="Connection"
                description="All network requests use this connection, including price updates."
            />

            <Field
                label="Connect through"
                hint={ROUTE_HINTS[draft.route]}
                error={isMissing ? "Enter the proxy address." : null}
            >
                <div className="flex items-center gap-2">
                    <Select
                        value={draft.route}
                        onValueChange={(route: ProxyRoute) => {
                            setDraft({ route, url: hasUrl(route) ? draft.url : "" })
                        }}
                    >
                        <SelectTrigger size="sm" className="w-52">
                            {ROUTE_LABELS[draft.route]}
                        </SelectTrigger>
                        <SelectPopup>
                            {ROUTES.map((option) => (
                                <SelectItem key={option} value={option}>
                                    {ROUTE_LABELS[option]}
                                </SelectItem>
                            ))}
                        </SelectPopup>
                    </Select>

                    {hasUrl(draft.route) ? (
                        <Input
                            size="sm"
                            isMono
                            className="min-w-0 flex-1"
                            autoComplete="off"
                            placeholder={ROUTE_PLACEHOLDERS[draft.route]}
                            value={draft.url}
                            onChange={(e) => {
                                setDraft({ route: draft.route, url: e.target.value })
                            }}
                        />
                    ) : null}

                    <Button
                        type="submit"
                        variant="secondary"
                        size="sm"
                        isLoading={isPending}
                        disabled={isMissing || isUnchanged}
                    >
                        Save
                    </Button>
                </div>
            </Field>

            {draft.route === "system" ? <SystemRouteNote /> : null}

            <Callout tone="info" heading="Connection changes apply to every chain">
                Jelly uses these settings the next time it connects.
            </Callout>
        </form>
    )
}
