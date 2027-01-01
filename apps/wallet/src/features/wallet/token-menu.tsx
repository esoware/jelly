import { useQuery, useSuspenseQuery } from "@tanstack/react-query"
import { useState } from "react"

import { ContractCard, LabelFields } from "@/features/wallet/token-form.tsx"
import type { TokenLabel } from "@/features/wallet/token-form.tsx"
import type { ChainId, Coin, CustomToken, TokenHit, TokenRecord } from "@/ipc/bindings.gen.ts"
import { hasCode, ipc } from "@/ipc/client.ts"
import { assetDecimals, chainMeta, chainName, coinMeta } from "@/lib/chain.ts"
import { describeFailure } from "@/lib/failure.ts"
import { matchesToken, tokenEntries, withTokenHidden } from "@/lib/token.ts"
import type { TokenEntry } from "@/lib/token.ts"
import { moneyKeys } from "@/query/money.ts"
import { useIpcMutation } from "@/query/mutation.ts"
import { tokenKeys, tokenQueries } from "@/query/token.ts"
import { txKeys } from "@/query/tx.ts"
import { Button } from "@/ui/button.tsx"
import { Callout } from "@/ui/callout.tsx"
import { Card } from "@/ui/card.tsx"
import { Checkbox } from "@/ui/checkbox.tsx"
import { EmptyState } from "@/ui/empty-state.tsx"
import { Icon } from "@/ui/icon.tsx"
import {
    MenuGroup,
    MenuItem,
    MenuPanel,
    MenuPanelList,
    MenuPanelPage,
    MenuPanelSearch,
} from "@/ui/menu.tsx"
import { MiddleTruncate } from "@/ui/middle-truncate.tsx"
import { StepTransition } from "@/ui/step-transition.tsx"
import { Switch } from "@/ui/switch.tsx"
import { useSettled } from "@/ui/use-settled.ts"
import { DetailList } from "@/widgets/copyable.tsx"
import { ListStatus } from "@/widgets/list-status.tsx"
import { AssetLogo, TokenAvatar } from "@/widgets/logos.tsx"

const TOKEN_CHANGE_KEYS = [tokenKeys.root, moneyKeys.root, txKeys.root]

const SEARCH_DELAY_MS = 500

const SKELETON_ROWS = 3

interface EntrySwitchProps {
    entry: TokenEntry
}

function EntrySwitch({ entry }: EntrySwitchProps) {
    const { token } = entry
    const setHidden = useIpcMutation<null, boolean>({
        mutationFn: (isHidden) => ipc.setTokenHidden(token, isHidden),
        invalidates: TOKEN_CHANGE_KEYS,
        optimistic: (client, isHidden) => {
            client.setQueryData(tokenQueries.all().queryKey, (current) =>
                current === undefined ? current : withTokenHidden(current, token, isHidden),
            )
        },
        errorTitle: "Could not change the token",
    })
    return (
        <Switch
            checked={!entry.isHidden}
            onCheckedChange={(isShown) => {
                setHidden.mutate(!isShown)
            }}
        />
    )
}

interface TokenNameProps {
    name: string
    symbol: string
    contract: string
}

function TokenName({ name, symbol, contract }: TokenNameProps) {
    return (
        <span className="flex min-w-0 flex-1 flex-col">
            <span className="flex min-w-0 items-baseline gap-2">
                <span className="min-w-0 truncate font-medium">{name}</span>
                <span className="max-w-24 shrink-0 truncate text-caption text-fg-faint">
                    {symbol}
                </span>
            </span>
            <MiddleTruncate
                value={contract}
                hasTooltip={false}
                className="font-mono text-caption text-fg-muted"
            />
        </span>
    )
}

interface EntryItemProps {
    entry: TokenEntry
    onOpen: (entry: TokenEntry) => void
}

function EntryItem({ entry, onOpen }: EntryItemProps) {
    return (
        <MenuItem
            shouldStayOpen
            className="gap-3 py-1.5"
            onClick={() => {
                onOpen(entry)
            }}
        >
            <span
                data-hidden={entry.isHidden}
                className="flex min-w-0 flex-1 items-center gap-3 transition-opacity data-[hidden=true]:opacity-50"
            >
                <AssetLogo asset={entry.asset} className="size-7" />
                <TokenName name={entry.name} symbol={entry.symbol} contract={entry.contract} />
            </span>
            <span
                className="flex shrink-0"
                onClick={(e) => {
                    e.stopPropagation()
                }}
            >
                <EntrySwitch entry={entry} />
            </span>
        </MenuItem>
    )
}

interface HitItemProps {
    chain: ChainId
    hit: TokenHit
    onOpen: (hit: TokenHit) => void
}

function HitItem({ chain, hit, onOpen }: HitItemProps) {
    const [isSeen, setIsSeen] = useState(false)
    const logo = useQuery({
        ...tokenQueries.logo(chain, hit.contract, hit.hasLogo),
        enabled: isSeen,
    })
    const symbol = hit.symbol ?? ""

    function watchVisibility(node: HTMLSpanElement): () => void {
        const observer = new IntersectionObserver((entries) => {
            if (entries.some((entry) => entry.isIntersecting)) {
                setIsSeen(true)
                observer.disconnect()
            }
        })
        observer.observe(node)
        return () => {
            observer.disconnect()
        }
    }

    return (
        <MenuItem
            shouldStayOpen
            className="gap-3 py-1.5"
            onClick={() => {
                onOpen(hit)
            }}
        >
            <span ref={watchVisibility} className="flex shrink-0">
                <TokenAvatar
                    symbol={symbol}
                    contract={hit.contract}
                    logo={logo.data ?? null}
                    className="size-7"
                />
            </span>
            <TokenName name={hit.name ?? "Unnamed token"} symbol={symbol} contract={hit.contract} />
            <Icon name="add" />
        </MenuItem>
    )
}

interface EntryGroupProps {
    label: string
    entries: readonly TokenEntry[]
    onOpen: (entry: TokenEntry) => void
}

function EntryGroup({ label, entries, onOpen }: EntryGroupProps) {
    return entries.length === 0 ? null : (
        <MenuGroup label={label}>
            {entries.map((entry) => (
                <EntryItem key={entry.key} entry={entry} onOpen={onOpen} />
            ))}
        </MenuGroup>
    )
}

interface TokenListProps {
    chain: ChainId
    entries: readonly TokenEntry[]
    query: string
    isReturning: boolean
    onQueryChange: (query: string) => void
    onOpenEntry: (entry: TokenEntry) => void
    onOpenHit: (hit: TokenHit) => void
}

function TokenList({
    chain,
    entries,
    query,
    isReturning,
    onQueryChange,
    onOpenEntry,
    onOpenHit,
}: TokenListProps) {
    const term = query.trim()
    const settledTerm = useSettled(term, SEARCH_DELAY_MS)
    const search = useQuery(tokenQueries.search(chain, term === "" ? "" : settledTerm))
    const found = search.data ?? []
    const foundContracts = new Set(found.map((hit) => hit.contract))
    const contracts = new Set(entries.map((entry) => entry.contract))
    const matches = entries.filter(
        (entry) => matchesToken(entry, term.toLowerCase()) || foundContracts.has(entry.contract),
    )
    const hits = found.filter((hit) => !contracts.has(hit.contract))
    const refusal = hasCode(search.error, "invalid_input") ? search.error : null
    const { tokenIndex } = chainMeta(chain)
    const source = tokenIndex === null ? "" : ` Results come from ${tokenIndex}.`

    return (
        <>
            <MenuPanelSearch
                placeholder="Search or paste a contract"
                query={query}
                shouldTakeFocus={isReturning}
                onClear={() => {
                    onQueryChange("")
                }}
            />
            <MenuPanelList>
                {term === "" ? (
                    <>
                        <EntryGroup
                            label="Recommended"
                            entries={entries.filter((entry) => entry.record === null)}
                            onOpen={onOpenEntry}
                        />
                        <EntryGroup
                            label="Added by you"
                            entries={entries.filter((entry) => entry.record !== null)}
                            onOpen={onOpenEntry}
                        />
                    </>
                ) : (
                    <>
                        <EntryGroup label="In this wallet" entries={matches} onOpen={onOpenEntry} />
                        {refusal === null ? (
                            <ListStatus
                                state={search}
                                isEmpty={hits.length === 0 && matches.length === 0}
                                errorTitle="Could not search for more tokens"
                                emptyTitle="No tokens found"
                                emptyDescription="Check the spelling, or paste the contract address."
                                skeletonRowCount={SKELETON_ROWS}
                                isCompact
                            >
                                {hits.length === 0 ? null : (
                                    <MenuGroup label="More tokens">
                                        {hits.map((hit) => (
                                            <HitItem
                                                key={hit.contract}
                                                chain={chain}
                                                hit={hit}
                                                onOpen={onOpenHit}
                                            />
                                        ))}
                                    </MenuGroup>
                                )}
                            </ListStatus>
                        ) : (
                            <EmptyState
                                isCompact
                                title="No token found"
                                description={describeFailure(refusal)}
                            />
                        )}
                    </>
                )}
            </MenuPanelList>
            <p className="shrink-0 border-t border-edge px-3 py-2 text-caption text-fg-faint">
                {term === ""
                    ? "To add another token, search for it or paste its contract."
                    : `Anyone can create a token.${source}`}
            </p>
        </>
    )
}

interface TokenTitleProps {
    entry: TokenEntry
}

function TokenTitle({ entry }: TokenTitleProps) {
    return (
        <>
            <AssetLogo asset={entry.asset} className="size-7" />
            <span className="flex min-w-0 flex-1 items-baseline gap-2 pr-2">
                <span className="min-w-0 truncate text-title">{entry.name}</span>
                <span className="max-w-24 shrink-0 truncate text-caption text-fg-faint">
                    {entry.symbol}
                </span>
            </span>
        </>
    )
}

interface DetailPageProps {
    chain: ChainId
    entry: TokenEntry
    onBack: () => void
    onEdit: () => void
}

function DetailPage({ chain, entry, onBack, onEdit }: DetailPageProps) {
    const { record } = entry
    const remove = useIpcMutation<null, CustomToken>({
        mutationFn: ipc.removeToken,
        errorTitle: "Could not remove the token",
        invalidates: TOKEN_CHANGE_KEYS,
        successToast: `Removed ${entry.symbol}`,
        onDone: onBack,
    })

    return (
        <MenuPanelPage
            title={<TokenTitle entry={entry} />}
            onBack={onBack}
            footer={
                record === null ? null : (
                    <>
                        <Button
                            variant="ghost-danger"
                            isLoading={remove.isPending}
                            onClick={() => {
                                remove.mutate(record.token)
                            }}
                        >
                            <Icon name="remove" />
                            Remove
                        </Button>
                        <Button variant="secondary" onClick={onEdit}>
                            <Icon name="rename" />
                            Edit
                        </Button>
                    </>
                )
            }
        >
            <ContractCard chain={chain} contract={entry.contract} />
            <DetailList
                items={[
                    { label: "Decimals", value: String(assetDecimals(entry.asset)) },
                    {
                        label: "Source",
                        value: record === null ? "Recommended by Jelly" : "Added by you",
                    },
                ]}
            />
            <Card className="p-3">
                <label className="flex items-center justify-between gap-3">
                    <span className="flex min-w-0 flex-col">
                        <span className="text-body font-medium">Show in this wallet</span>
                        <span className="text-caption text-fg-muted">
                            A hidden token leaves balances, menus, and activity, except for pending
                            sends.
                        </span>
                    </span>
                    <EntrySwitch entry={entry} />
                </label>
            </Card>
        </MenuPanelPage>
    )
}

interface EditPageProps {
    record: TokenRecord
    onBack: () => void
}

function EditPage({ record, onBack }: EditPageProps) {
    const { token } = record
    const [label, setLabel] = useState<TokenLabel>({
        name: record.name,
        symbol: record.symbol,
        logo: record.logo,
    })
    const isUnchanged =
        label.name.trim() === record.name &&
        label.symbol.trim() === record.symbol &&
        label.logo?.image === record.logo?.image
    const canSave = !isUnchanged && label.name.trim() !== "" && label.symbol.trim() !== ""
    const save = useIpcMutation<null>({
        mutationFn: () =>
            ipc.updateToken(token, label.name, label.symbol, label.logo?.image ?? null),
        errorTitle: "Could not update the token",
        invalidates: [tokenKeys.root],
        successToast: "Token updated",
        onDone: onBack,
    })

    return (
        <MenuPanelPage
            title={<span className="text-title">Edit token</span>}
            onBack={onBack}
            onSubmit={() => {
                if (canSave && !save.isPending) {
                    save.mutate()
                }
            }}
            footer={
                <Button type="submit" isLoading={save.isPending} disabled={!canSave}>
                    Save
                </Button>
            }
        >
            <p className="text-body text-fg-muted">
                This only changes how the token looks in this wallet.
            </p>
            <LabelFields
                label={label}
                contract={token.contract}
                onChange={(next) => {
                    setLabel((current) => ({ ...current, ...next }))
                }}
            />
        </MenuPanelPage>
    )
}

function listingText(isListed: boolean | null, isPending: boolean): string {
    if (isPending) {
        return "Checking..."
    }
    if (isListed === null) {
        return "Could not check"
    }
    return isListed ? "Listed" : "Not listed"
}

interface TokenWarningProps {
    resembles: Coin | null
}

function TokenWarning({ resembles }: TokenWarningProps) {
    return resembles === null ? (
        <Callout tone="warn" heading="Verify the contract">
            Anyone can create a token with any name and logo. Compare the contract above with the
            one on the project&apos;s official website.
        </Callout>
    ) : (
        <Callout tone="danger" heading="This may be an imitation">
            {`This token is named like ${coinMeta(resembles).name}, but Jelly does not know this contract. Compare the contract above with the one on the official website.`}
        </Callout>
    )
}

interface ReviewPageProps {
    chain: ChainId
    hit: TokenHit
    onBack: () => void
}

function ReviewPage({ chain, hit, onBack }: ReviewPageProps) {
    const { contract } = hit
    const inspection = useQuery(tokenQueries.inspection(chain, hit))
    const listing = useQuery(tokenQueries.listing(chain, contract))
    const foundLogo = useQuery(tokenQueries.logo(chain, contract, hit.hasLogo))
    const [edits, setEdits] = useState<Partial<TokenLabel>>({})
    const [isVerified, setIsVerified] = useState(false)

    const read = inspection.data ?? null
    const label: TokenLabel = {
        name: (read ?? hit).name ?? "",
        symbol: (read ?? hit).symbol ?? "",
        logo: foundLogo.data ?? listing.data?.logo ?? null,
        ...edits,
    }
    const resembles = read?.resembles ?? null
    const isRefused = hasCode(inspection.error, "invalid_input")

    const add = useIpcMutation<null, CustomToken>({
        mutationFn: (token) =>
            ipc.addToken(token, label.name, label.symbol, label.logo?.image ?? null),
        errorTitle: "Could not add the token",
        invalidates: TOKEN_CHANGE_KEYS,
        successToast: () => `Added ${label.symbol.trim()} on ${chainName(chain)}`,
        onDone: onBack,
    })
    const canAdd =
        read !== null &&
        label.name.trim() !== "" &&
        label.symbol.trim() !== "" &&
        (resembles === null || isVerified)

    if (inspection.error !== null) {
        return (
            <MenuPanelPage
                title={<span className="text-title">Add token</span>}
                onBack={onBack}
                footer={
                    isRefused ? null : (
                        <Button
                            isLoading={inspection.isFetching}
                            onClick={() => {
                                void inspection.refetch()
                            }}
                        >
                            Try again
                        </Button>
                    )
                }
            >
                <ContractCard chain={chain} contract={contract} />
                <Callout
                    tone="danger"
                    heading={isRefused ? "This token cannot be added" : "Could not read this token"}
                >
                    {describeFailure(inspection.error)}
                </Callout>
            </MenuPanelPage>
        )
    }

    return (
        <MenuPanelPage
            title={<span className="text-title">Add token</span>}
            onBack={onBack}
            onSubmit={() => {
                if (canAdd && !add.isPending) {
                    add.mutate(read.token)
                }
            }}
            footer={
                <Button type="submit" isLoading={add.isPending} disabled={!canAdd}>
                    Add token
                </Button>
            }
        >
            <LabelFields
                label={label}
                contract={contract}
                isLogoPending={label.logo === null && (foundLogo.isLoading || listing.isLoading)}
                onChange={(next) => {
                    setEdits((current) => ({ ...current, ...next }))
                }}
            />
            <ContractCard chain={chain} contract={contract} />
            <TokenWarning resembles={resembles} />
            {resembles === null ? null : (
                <label className="flex items-center gap-2 text-body">
                    <Checkbox checked={isVerified} onCheckedChange={setIsVerified} />
                    I compared this contract with the official website.
                </label>
            )}
            <DetailList
                items={[
                    {
                        label: "Decimals",
                        value: read === null ? "Checking..." : String(read.token.decimals),
                    },
                    {
                        label: "CoinGecko",
                        value: listingText(listing.data?.isOnCoingecko ?? null, listing.isPending),
                    },
                ]}
            />
        </MenuPanelPage>
    )
}

type Page =
    | { kind: "list"; isReturning: boolean }
    | { kind: "detail"; key: string }
    | { kind: "edit"; key: string }
    | { kind: "review"; hit: TokenHit }

const FIRST_PAGE: Page = { kind: "list", isReturning: false }

const RETURN_PAGE: Page = { kind: "list", isReturning: true }

const PAGE_STEPS = { list: 0, detail: 1, review: 1, edit: 2 } as const satisfies Record<
    Page["kind"],
    number
>

interface TokenMenuProps {
    chain: ChainId
}

export function TokenMenu({ chain }: TokenMenuProps) {
    const tokens = useSuspenseQuery(tokenQueries.all()).data
    const [query, setQuery] = useState("")
    const [page, setPage] = useState(FIRST_PAGE)
    const entries = tokenEntries(chain, tokens)
    const entry =
        page.kind === "detail" || page.kind === "edit"
            ? entries.find((candidate) => candidate.key === page.key)
            : undefined
    const record = entry?.record ?? null

    function goBack(): void {
        setPage(page.kind === "edit" ? { kind: "detail", key: page.key } : RETURN_PAGE)
    }

    let content = (
        <TokenList
            chain={chain}
            entries={entries}
            query={query}
            isReturning={page.kind === "list" && page.isReturning}
            onQueryChange={setQuery}
            onOpenEntry={(opened) => {
                setPage({ kind: "detail", key: opened.key })
            }}
            onOpenHit={(hit) => {
                setPage({ kind: "review", hit })
            }}
        />
    )
    if (page.kind === "review") {
        content = <ReviewPage chain={chain} hit={page.hit} onBack={goBack} />
    } else if (page.kind === "edit" && record !== null) {
        content = <EditPage record={record} onBack={goBack} />
    } else if (page.kind === "detail" && entry !== undefined) {
        content = (
            <DetailPage
                chain={chain}
                entry={entry}
                onBack={goBack}
                onEdit={() => {
                    setPage({ kind: "edit", key: entry.key })
                }}
            />
        )
    }

    return (
        <MenuPanel
            label={
                <>
                    <Icon name="tokens" className="size-icon-md text-fg-muted" />
                    Manage tokens
                </>
            }
            query={query}
            onQueryChange={setQuery}
            onBack={page.kind === "list" ? undefined : goBack}
            onClosed={() => {
                setPage(FIRST_PAGE)
            }}
        >
            <StepTransition step={PAGE_STEPS[page.kind]} className="flex min-h-0 flex-1 flex-col">
                {content}
            </StepTransition>
        </MenuPanel>
    )
}
