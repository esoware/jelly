import { useQuery } from "@tanstack/react-query"
import { useState } from "react"

import type { ChainId, WalletRecord } from "@/ipc/bindings.gen.ts"
import { ipc } from "@/ipc/client.ts"
import { allChains, assetSymbol, chainMeta, chainName, nativeAsset } from "@/lib/chain.ts"
import { MAX_U32, parseOptionalWhole, parsePastDate } from "@/lib/format.ts"
import type { Parsed } from "@/lib/format.ts"
import { chainKeys } from "@/query/chain.ts"
import { useIpcMutation } from "@/query/mutation.ts"
import { txKeys } from "@/query/tx.ts"
import {
    patchWallet,
    useActiveWallet,
    useHasOwnMoneroSeed,
    walletKeys,
    walletQueries,
} from "@/query/wallet.ts"
import { Button } from "@/ui/button.tsx"
import { Callout } from "@/ui/callout.tsx"
import { Field } from "@/ui/field.tsx"
import { Icon } from "@/ui/icon.tsx"
import { Input } from "@/ui/input.tsx"
import { Row } from "@/ui/row.tsx"
import { SectionHeader } from "@/ui/section-header.tsx"
import { Select, SelectItem, SelectPopup, SelectTrigger } from "@/ui/select.tsx"
import { Switch } from "@/ui/switch.tsx"
import { ListStatus } from "@/widgets/list-status.tsx"
import { ChainLogo } from "@/widgets/logos.tsx"

interface SavePollInterval {
    draft: string
    pollSecs: number | null
}

interface ChainRowProps {
    wallet: WalletRecord
    chain: ChainId
    isEnabled: boolean
    onEnabledChange: (isEnabled: boolean) => void
}

function ChainRow({ wallet, chain, isEnabled, onEnabledChange }: ChainRowProps) {
    const [draft, setDraft] = useState<string | null>(null)
    const storedSecs = wallet.pollSecs[chain] ?? null
    const value = draft ?? (storedSecs === null ? "" : String(storedSecs))
    const parsedDraft = parseOptionalWhole(value, MAX_U32, "Enter whole seconds.")
    const parsed: Parsed<number | null> =
        parsedDraft.isOk && parsedDraft.value === 0
            ? { isOk: false, error: "Enter at least one second." }
            : parsedDraft
    const savePoll = useIpcMutation<null, SavePollInterval>({
        mutationFn: (variables) => ipc.setPollInterval(chain, variables.pollSecs),
        invalidates: [walletKeys.root],
        optimistic: (client, variables) => {
            patchWallet(client, wallet.id, (row) => {
                const { [chain]: _stored, ...pollSecs } = row.pollSecs
                return {
                    ...row,
                    pollSecs:
                        variables.pollSecs === null
                            ? pollSecs
                            : { ...pollSecs, [chain]: variables.pollSecs },
                }
            })
        },
        successToast: (_data, variables) =>
            `${chainName(chain)} poll interval ${variables.pollSecs === null ? "reset" : "saved"}`,
        errorTitle: "Could not save the poll interval",
        onDone: (_data, variables) => {
            setDraft((current) => (current === variables.draft ? null : current))
        },
    })

    return (
        <div>
            <Row size="sm">
                <Switch checked={isEnabled} onCheckedChange={onEnabledChange} />
                <ChainLogo chain={chain} />
                <span className="flex w-36 shrink-0 items-baseline gap-1">
                    {chainName(chain)}
                    <span className="text-caption text-fg-faint">
                        {assetSymbol(nativeAsset(chain))}
                    </span>
                </span>

                <form
                    className="ml-auto flex shrink-0 items-center gap-2"
                    onSubmit={(e) => {
                        e.preventDefault()
                        if (parsed.isOk && !savePoll.isPending) {
                            savePoll.mutate({ draft: value, pollSecs: parsed.value })
                        }
                    }}
                >
                    <span className="text-caption text-fg-muted">Poll every</span>
                    <Input
                        size="sm"
                        isMono
                        className="w-16"
                        inputMode="numeric"
                        placeholder="Default"
                        value={value}
                        onChange={(e) => {
                            setDraft(e.target.value)
                        }}
                    />
                    <span className="text-caption text-fg-faint">s</span>
                    <Button
                        type="submit"
                        variant="secondary"
                        size="sm"
                        isLoading={savePoll.isPending}
                        disabled={!parsed.isOk}
                    >
                        Save
                    </Button>
                </form>
            </Row>
            {parsed.isOk ? null : (
                <p className="px-2 pb-1 text-right text-caption text-danger">{parsed.error}</p>
            )}
        </div>
    )
}

const RESTORE_HEIGHT_CHAIN: ChainId = "monero"

interface SaveRestoreHeight {
    draft: string
    height: number | null
}

interface RestoreHeightFormProps {
    wallet: WalletRecord
}

function RestoreHeightForm({ wallet }: RestoreHeightFormProps) {
    const [draft, setDraft] = useState<string | null>(null)
    const hasOwnMoneroSeed = useHasOwnMoneroSeed()
    const storedHeight = wallet.restoreHeights[RESTORE_HEIGHT_CHAIN] ?? null
    const value = draft ?? (storedHeight === null ? "" : String(storedHeight))
    const parsed = parseOptionalWhole(value, Number.MAX_SAFE_INTEGER, "Enter a whole block height.")

    const save = useIpcMutation<null, SaveRestoreHeight>({
        mutationFn: (variables) => ipc.setRestoreHeight(RESTORE_HEIGHT_CHAIN, variables.height),
        invalidates: [walletKeys.root],
        optimistic: (client, variables) => {
            patchWallet(client, wallet.id, (row) => {
                const { [RESTORE_HEIGHT_CHAIN]: _stored, ...restoreHeights } = row.restoreHeights
                return {
                    ...row,
                    restoreHeights:
                        variables.height === null
                            ? restoreHeights
                            : { ...restoreHeights, [RESTORE_HEIGHT_CHAIN]: variables.height },
                }
            })
        },
        successToast: "Restore height saved",
        errorTitle: "Could not save the restore height",
        onDone: (_data, variables) => {
            setDraft((current) => (current === variables.draft ? null : current))
        },
    })

    return (
        <form
            className="space-y-3 pt-3"
            onSubmit={(e) => {
                e.preventDefault()
                if (parsed.isOk && !save.isPending) {
                    save.mutate({ draft: value, height: parsed.value })
                }
            }}
        >
            <SectionHeader
                level="subsection"
                title={`${chainName(RESTORE_HEIGHT_CHAIN)} restore height`}
                description="Start scanning at this block."
            />

            <Callout tone="warn" heading="Choose a block before your first payment">
                {`A later block can leave funds out of your balance. Lowering the height restarts the scan. A blank height or 0 scans from ${hasOwnMoneroSeed ? "January 2017, the first Jelly can read" : "June 2018, before which no wallet like this existed"}. That can take hours.`}
            </Callout>
            <p className="text-caption text-fg-muted">
                If the saved scan is damaged, saving a height starts it over. Jelly then no longer
                follows payments that are on their way, so check in an explorer that one failed
                before you send it again.
            </p>

            <Field label="Height" error={parsed.isOk ? null : parsed.error}>
                <div className="flex items-center gap-2">
                    <Input
                        size="sm"
                        isMono
                        className="w-32"
                        inputMode="numeric"
                        placeholder="Not set"
                        value={value}
                        onChange={(e) => {
                            setDraft(e.target.value)
                        }}
                    />
                    <Button
                        type="submit"
                        variant="secondary"
                        size="sm"
                        isLoading={save.isPending}
                        disabled={!parsed.isOk}
                    >
                        Save
                    </Button>
                </div>
            </Field>
        </form>
    )
}

const DATE_CHARS = 10

interface RestoreDateFormProps {
    height: number | null
}

function RestoreDateForm({ height }: RestoreDateFormProps) {
    const [draft, setDraft] = useState("")
    const parsed = parsePastDate(draft)

    const save = useIpcMutation<null, number>({
        mutationFn: (firstUsedUnixSecs) =>
            ipc.setRestoreDate(RESTORE_HEIGHT_CHAIN, firstUsedUnixSecs),
        invalidates: [walletKeys.root],
        successToast: "Restore height saved",
        errorTitle: "Could not save the restore height",
        onDone: () => {
            setDraft("")
        },
    })

    return (
        <form
            onSubmit={(e) => {
                e.preventDefault()
                if (parsed.isOk && parsed.value !== null && !save.isPending) {
                    save.mutate(parsed.value)
                }
            }}
        >
            <Field
                label="Or the date of your first payment"
                error={parsed.isOk || draft.trim().length < DATE_CHARS ? null : parsed.error}
                hint={
                    height === null
                        ? "Jelly sets a height about three months before it, to be safe."
                        : `Jelly sets a height about three months before it, to be safe. It replaces ${String(height)}.`
                }
            >
                <div className="flex items-center gap-2">
                    <Input
                        size="sm"
                        isMono
                        className="w-32"
                        autoComplete="off"
                        placeholder="2023-05-31"
                        value={draft}
                        onChange={(e) => {
                            setDraft(e.target.value)
                        }}
                    />
                    <Button
                        type="submit"
                        variant="secondary"
                        size="sm"
                        isLoading={save.isPending}
                        disabled={!parsed.isOk || parsed.value === null}
                    >
                        Save
                    </Button>
                </div>
            </Field>
        </form>
    )
}

interface ReadHistoryAgainProps {
    chains: readonly ChainId[]
}

function ReadHistoryAgain({ chains }: ReadHistoryAgainProps) {
    const [chosen, setChosen] = useState<ChainId | null>(null)
    const chain = chains.find((entry) => entry === chosen) ?? chains.at(0)

    const read = useIpcMutation<null, ChainId>({
        mutationFn: (variables) => ipc.readHistoryAgain(variables),
        invalidates: [chainKeys.root],
        successToast: (_data, variables) => `Reading the ${chainName(variables)} history again`,
        errorTitle: "Could not read the history again",
    })

    if (chain === undefined) {
        return null
    }

    return (
        <div className="space-y-3 pt-3">
            <SectionHeader
                level="subsection"
                title="Read history again"
                description="Go through a chain's past transactions once more to fill gaps. This adds what was missed and deletes nothing, so a wrong entry stays in the list."
            />
            <div className="flex items-center gap-2">
                <Select<ChainId> value={chain} onValueChange={setChosen}>
                    <SelectTrigger size="sm" className="w-48">
                        <ChainLogo chain={chain} />
                        {chainName(chain)}
                    </SelectTrigger>
                    <SelectPopup>
                        {chains.map((option) => (
                            <SelectItem key={option} value={option}>
                                <ChainLogo chain={option} />
                                {chainName(option)}
                            </SelectItem>
                        ))}
                    </SelectPopup>
                </Select>
                <Button
                    variant="secondary"
                    size="sm"
                    isLoading={read.isPending}
                    onClick={() => {
                        read.mutate(chain)
                    }}
                >
                    <Icon name="sync" />
                    Read again
                </Button>
            </div>
        </div>
    )
}

interface ChainToggle {
    chain: ChainId
    isEnabled: boolean
}

interface WalletChainsProps {
    wallet: WalletRecord
}

function WalletChains({ wallet }: WalletChainsProps) {
    const toggle = useIpcMutation<null, ChainToggle>({
        mutationFn: (variables) => ipc.setChainEnabled(variables.chain, variables.isEnabled),
        invalidates: [chainKeys.root, walletKeys.root, txKeys.root],
        optimistic: (client, variables) => {
            patchWallet(client, wallet.id, (row) => {
                const others = row.enabledChains.filter((entry) => entry !== variables.chain)
                return {
                    ...row,
                    enabledChains: variables.isEnabled ? [...others, variables.chain] : others,
                }
            })
        },
        errorTitle: "Could not change the chain",
    })

    const enabledChains = new Set(wallet.enabledChains)

    return (
        <div className="space-y-3">
            <div className="-mx-2">
                {allChains().map((chain) => (
                    <ChainRow
                        key={chain}
                        wallet={wallet}
                        chain={chain}
                        isEnabled={enabledChains.has(chain)}
                        onEnabledChange={(isEnabled) => {
                            toggle.mutate({ chain, isEnabled })
                        }}
                    />
                ))}
            </div>

            <RestoreHeightForm wallet={wallet} />
            <RestoreDateForm height={wallet.restoreHeights[RESTORE_HEIGHT_CHAIN] ?? null} />
            <ReadHistoryAgain
                chains={allChains().filter(
                    (chain) => enabledChains.has(chain) && chainMeta(chain).canRereadHistory,
                )}
            />
        </div>
    )
}

export function ChainsView() {
    const wallets = useQuery(walletQueries.all())
    const { wallet } = useActiveWallet()

    return (
        <>
            <SectionHeader
                level="page"
                title="Chains"
                description="Disabling a chain stops updates but keeps its addresses and history."
            />

            <ListStatus
                state={wallets}
                isEmpty={wallet === null}
                errorTitle="Could not load the chains"
                emptyTitle="Wallet not found"
                skeletonRowCount={allChains().length}
                skeletonClassName="h-6"
                isCompact
            >
                {wallet === null ? null : <WalletChains wallet={wallet} />}
            </ListStatus>
        </>
    )
}
