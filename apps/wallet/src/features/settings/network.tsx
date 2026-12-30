import { useQuery, useSuspenseQuery } from "@tanstack/react-query"
import { Fragment, useState } from "react"

import { ProxyEditor } from "@/features/settings/proxy-editor.tsx"
import type {
    ChainId,
    EndpointOrigin,
    EndpointRecord,
    ProbeFailure,
    ProbeReport,
    ProxySetting,
    Transport,
} from "@/ipc/bindings.gen.ts"
import { ipc } from "@/ipc/client.ts"
import { allChains, chainName } from "@/lib/chain.ts"
import { endpointQueries } from "@/query/endpoint.ts"
import { useIpcMutation } from "@/query/mutation.ts"
import { settingKeys, settingQueries } from "@/query/setting.ts"
import { Button } from "@/ui/button.tsx"
import { Callout } from "@/ui/callout.tsx"
import { Checkbox } from "@/ui/checkbox.tsx"
import { Dialog, DialogBody, DialogHeader, DialogPopup, DialogTitle } from "@/ui/dialog.tsx"
import { Field } from "@/ui/field.tsx"
import { Icon } from "@/ui/icon.tsx"
import { Input } from "@/ui/input.tsx"
import { Mono } from "@/ui/mono.tsx"
import { Row } from "@/ui/row.tsx"
import { SectionHeader } from "@/ui/section-header.tsx"
import { Select, SelectItem, SelectPopup, SelectTrigger } from "@/ui/select.tsx"
import { Switch } from "@/ui/switch.tsx"
import { TooltipText } from "@/ui/tooltip.tsx"
import { ListStatus } from "@/widgets/list-status.tsx"

const ORIGIN_LABELS: Record<EndpointOrigin, string> = {
    pinned: "Pinned",
    user: "Custom",
    default: "Default",
}

const TRANSPORT_LABELS: Record<Transport, string> = {
    electrum_ssl: "Electrum",
    http_jsonrpc: "HTTP JSON-RPC",
    ws_jsonrpc: "WebSocket JSON-RPC",
    monero_rpc: "Monero RPC",
    tron_http: "TRON HTTP",
    blockbook: "Blockbook",
    fee_api: "Fee API",
    history_api: "History API",
}

interface ProbeOutcome {
    tone: "info" | "danger"
    heading: string
    detail: string
}

const NO_ANSWER = { tone: "danger", heading: "Endpoint did not answer" } as const

const UNUSABLE_ANSWER = { tone: "danger", heading: "Endpoint gave no usable answer" } as const

const PROBE_FAILURE_OUTCOMES: Record<ProbeFailure, ProbeOutcome> = {
    timed_out: { ...NO_ANSWER, detail: "The endpoint did not answer in time." },
    no_connection: { ...NO_ANSWER, detail: "Jelly could not connect to the endpoint." },
    tls: { ...NO_ANSWER, detail: "The endpoint's secure connection could not be verified." },
    certificate_dates: {
        ...NO_ANSWER,
        detail: "The endpoint's certificate is not valid today. Check this computer's date and time.",
    },
    login_required: {
        ...UNUSABLE_ANSWER,
        detail: "The endpoint asks for a login. Put the user name and password in the URL. A Monero node started with a login of its own accepts only a kind Jelly does not support.",
    },
    dropped: { ...NO_ANSWER, detail: "The connection closed before the endpoint answered." },
    http_status: { ...UNUSABLE_ANSWER, detail: "The endpoint answered with an error." },
    rate_limited: {
        ...UNUSABLE_ANSWER,
        detail: "The endpoint is limiting requests. Try again later.",
    },
    bad_answer: {
        ...UNUSABLE_ANSWER,
        detail: "The endpoint answered with something Jelly cannot read.",
    },
    not_probed: {
        tone: "info",
        heading: "Endpoint not checked",
        detail: "Jelly cannot check this kind of endpoint on this network.",
    },
}

function describeProbe(report: ProbeReport): ProbeOutcome {
    switch (report.kind) {
        case "reachable": {
            return {
                tone: "info",
                heading: "Endpoint answered",
                detail: `The round trip took ${String(Math.round(report.latencyMs))} ms.`,
            }
        }
        case "wrong_network": {
            return {
                tone: "danger",
                heading: "Endpoint is on another network",
                detail: "This endpoint serves a different network.",
            }
        }
        case "key_changed": {
            return {
                tone: "danger",
                heading: "Endpoint has a new key",
                detail: "A reinstall changes the key, but so does someone who intercepts the connection. Trust the new key only if you know why it changed.",
            }
        }
        case "unreachable": {
            return PROBE_FAILURE_OUTCOMES[report.failure]
        }
    }
}

function ProxyForm() {
    const settings = useSuspenseQuery(settingQueries.all())
    const save = useIpcMutation<null, ProxySetting | null>({
        mutationFn: ipc.setProxy,
        invalidates: [settingKeys.root],
        successToast: "Proxy settings saved",
        errorTitle: "Could not save the proxy settings",
    })

    return (
        <ProxyEditor
            key={JSON.stringify(settings.data.proxy)}
            proxy={settings.data.proxy}
            onSave={(proxy) => {
                save.mutate(proxy)
            }}
            isPending={save.isPending}
        />
    )
}

interface NetworkSettingsButtonProps {
    className?: string | undefined
}

export function NetworkSettingsButton({ className }: NetworkSettingsButtonProps) {
    const [isOpen, setIsOpen] = useState(false)

    return (
        <>
            <Button
                variant="ghost"
                size="sm"
                className={className}
                onClick={() => {
                    setIsOpen(true)
                }}
            >
                <Icon name="settings" />
                Network settings
            </Button>
            <Dialog open={isOpen} onOpenChange={setIsOpen}>
                <DialogPopup size="lg">
                    <DialogHeader>
                        <DialogTitle>Network settings</DialogTitle>
                    </DialogHeader>
                    <DialogBody hasFooter={false}>
                        <ProxyForm />
                    </DialogBody>
                </DialogPopup>
            </Dialog>
        </>
    )
}

interface EndpointRowProps {
    endpoint: EndpointRecord
    isProbing: boolean
    onProbe: () => void
    onPinnedChange: (isPinned: boolean) => void
    onEnabledChange: (isEnabled: boolean) => void
    onRemove: () => void
}

function EndpointRow({
    endpoint,
    isProbing,
    onProbe,
    onPinnedChange,
    onEnabledChange,
    onRemove,
}: EndpointRowProps) {
    const isPinned = endpoint.origin === "pinned"

    return (
        <Row
            size="sm"
            data-enabled={endpoint.isEnabled}
            className="data-[enabled=false]:opacity-40"
        >
            <TooltipText
                content={
                    <>
                        <p>{endpoint.url}</p>
                        {endpoint.note === null ? null : (
                            <p className="text-fg-faint">{endpoint.note}</p>
                        )}
                        <p className="text-fg-faint">
                            {TRANSPORT_LABELS[endpoint.transport]}, {ORIGIN_LABELS[endpoint.origin]}
                        </p>
                    </>
                }
                render={<span className="min-w-0 flex-1 truncate font-mono text-caption" />}
            >
                {endpoint.url}
            </TooltipText>

            <Button variant="ghost" size="icon-sm" isLoading={isProbing} onClick={onProbe}>
                <Icon name="probe" />
            </Button>
            <Button
                variant="ghost"
                size="icon-sm"
                onClick={() => {
                    onPinnedChange(!isPinned)
                }}
            >
                <Icon name={isPinned ? "pinOff" : "pin"} />
            </Button>
            {endpoint.origin === "user" ? (
                <Button variant="ghost-danger" size="icon-sm" onClick={onRemove}>
                    <Icon name="remove" />
                </Button>
            ) : null}
            <Switch checked={endpoint.isEnabled} onCheckedChange={onEnabledChange} />
        </Row>
    )
}

interface AddEndpoint {
    chain: ChainId
    url: string
    shouldAllowInsecure: boolean
}

interface AddEndpointFormProps {
    chain: ChainId
}

function AddEndpointForm({ chain }: AddEndpointFormProps) {
    const [url, setUrl] = useState("")
    const [shouldAllowInsecure, setShouldAllowInsecure] = useState(false)
    const trimmedUrl = url.trim()

    const add = useIpcMutation<null, AddEndpoint>({
        mutationFn: (variables) =>
            ipc.addEndpoint(variables.chain, variables.url, variables.shouldAllowInsecure),
        invalidates: (variables) => [endpointQueries.list(variables.chain).queryKey],
        successToast: "Endpoint added",
        errorTitle: "Could not add the endpoint",
        onDone: (_data, variables) => {
            if (variables.chain === chain) {
                setUrl("")
                setShouldAllowInsecure(false)
            }
        },
    })

    return (
        <form
            className="pt-2"
            onSubmit={(e) => {
                e.preventDefault()
                if (trimmedUrl !== "" && !add.isPending) {
                    add.mutate({ chain, url: trimmedUrl, shouldAllowInsecure })
                }
            }}
        >
            <Field
                label="Add an endpoint"
                hint="Whoever runs an endpoint decides which balances and payments Jelly shows. Add only one you run or trust."
            >
                <div className="flex items-center gap-3">
                    <Input
                        size="sm"
                        isMono
                        className="min-w-0 flex-1"
                        placeholder="https://host, ssl://host:50002, or tcp://host:50001"
                        autoComplete="off"
                        value={url}
                        onChange={(e) => {
                            setUrl(e.target.value)
                        }}
                    />
                    <label className="flex shrink-0 items-center gap-2 text-body">
                        <Checkbox
                            checked={shouldAllowInsecure}
                            onCheckedChange={setShouldAllowInsecure}
                        />
                        Allow unencrypted connection
                    </label>
                    <Button
                        type="submit"
                        variant="secondary"
                        size="sm"
                        isLoading={add.isPending}
                        disabled={trimmedUrl === ""}
                    >
                        Add
                    </Button>
                </div>
            </Field>
        </form>
    )
}

const SKELETON_ROWS = 3

interface EndpointTarget {
    chain: ChainId
    url: string
}

interface EnableEndpoint extends EndpointTarget {
    isEnabled: boolean
}

interface PinEndpoint extends EndpointTarget {
    isPinned: boolean
}

function ChainEndpoints() {
    const [chain, setChain] = useState<ChainId>("ethereum")

    const endpoints = useQuery(endpointQueries.list(chain))

    const saveEnabled = useIpcMutation<null, EnableEndpoint>({
        mutationFn: (variables) =>
            ipc.setEndpointEnabled(variables.chain, variables.url, variables.isEnabled),
        invalidates: (variables) => [endpointQueries.list(variables.chain).queryKey],
        optimistic: (client, variables) => {
            client.setQueryData(endpointQueries.list(variables.chain).queryKey, (rows) =>
                rows?.map((row) =>
                    row.url === variables.url ? { ...row, isEnabled: variables.isEnabled } : row,
                ),
            )
        },
        errorTitle: "Could not update the endpoint",
    })

    const savePinned = useIpcMutation<null, PinEndpoint>({
        mutationFn: (variables) =>
            ipc.setEndpointPinned(variables.chain, variables.url, variables.isPinned),
        invalidates: (variables) => [endpointQueries.list(variables.chain).queryKey],
        errorTitle: "Could not update the endpoint",
    })

    const remove = useIpcMutation<null, EndpointTarget>({
        mutationFn: (target) => ipc.deleteEndpointOverride(target.chain, target.url),
        invalidates: (target) => [endpointQueries.list(target.chain).queryKey],
        successToast: "Endpoint removed",
        errorTitle: "Could not remove the endpoint",
    })

    const probe = useIpcMutation<ProbeReport, EndpointTarget>({
        mutationFn: (target) => ipc.probeEndpoint(target.chain, target.url),
        errorTitle: "Could not probe the endpoint",
    })

    const trust = useIpcMutation<null, EndpointTarget & { spkiSha256: string }>({
        mutationFn: (target) => ipc.trustEndpointKey(target.chain, target.url, target.spkiSha256),
        successToast: "New key trusted",
        errorTitle: "Could not trust the new key",
        onDone: () => {
            probe.reset()
        },
    })

    const newKey = probe.data?.kind === "key_changed" ? probe.data.spkiSha256 : null
    const rows = endpoints.data ?? []
    const probedUrl = probe.variables?.chain === chain ? probe.variables.url : null
    const probingUrl = probe.isPending ? probedUrl : null
    const outcome =
        probedUrl === null || probe.data === undefined ? null : describeProbe(probe.data)

    return (
        <div className="space-y-3">
            <SectionHeader
                level="subsection"
                title="Endpoints"
                description="Jelly tries another endpoint when one fails. Pinned endpoints take priority."
                actions={
                    <Select value={chain} onValueChange={setChain}>
                        <SelectTrigger size="sm" className="w-36">
                            {chainName(chain)}
                        </SelectTrigger>
                        <SelectPopup>
                            {allChains().map((option) => (
                                <SelectItem key={option} value={option}>
                                    {chainName(option)}
                                </SelectItem>
                            ))}
                        </SelectPopup>
                    </Select>
                }
            />

            <div className="-mx-2">
                <ListStatus
                    state={endpoints}
                    isEmpty={rows.length === 0}
                    errorTitle="Could not load the endpoints"
                    emptyTitle="No endpoints configured"
                    emptyDescription={`Add an endpoint below to use ${chainName(chain)}.`}
                    skeletonRowCount={SKELETON_ROWS}
                    skeletonClassName="h-6"
                    isCompact
                >
                    {rows.map((endpoint) => (
                        <Fragment key={endpoint.url}>
                            <EndpointRow
                                endpoint={endpoint}
                                isProbing={probingUrl === endpoint.url}
                                onProbe={() => {
                                    probe.mutate({ chain, url: endpoint.url })
                                }}
                                onPinnedChange={(isPinned) => {
                                    savePinned.mutate({ chain, url: endpoint.url, isPinned })
                                }}
                                onEnabledChange={(isEnabled) => {
                                    saveEnabled.mutate({ chain, url: endpoint.url, isEnabled })
                                }}
                                onRemove={() => {
                                    remove.mutate({ chain, url: endpoint.url })
                                }}
                            />
                            {outcome !== null && probedUrl === endpoint.url ? (
                                <Callout tone={outcome.tone} heading={outcome.heading}>
                                    {outcome.detail}
                                </Callout>
                            ) : null}
                            {newKey !== null && probedUrl === endpoint.url ? (
                                <div className="flex items-center gap-3 px-2">
                                    <Mono value={newKey} className="min-w-0 flex-1 text-caption" />
                                    <Button
                                        variant="secondary"
                                        size="sm"
                                        isLoading={trust.isPending}
                                        onClick={() => {
                                            trust.mutate({
                                                chain,
                                                url: endpoint.url,
                                                spkiSha256: newKey,
                                            })
                                        }}
                                    >
                                        Trust new key
                                    </Button>
                                </div>
                            ) : null}
                        </Fragment>
                    ))}
                </ListStatus>
            </div>

            <AddEndpointForm chain={chain} />
        </div>
    )
}

export function NetworkView() {
    return (
        <>
            <SectionHeader
                level="page"
                title="Network"
                description="Choose how Jelly connects and which endpoints it uses for each chain."
            />

            <ProxyForm />
            <ChainEndpoints />
        </>
    )
}
