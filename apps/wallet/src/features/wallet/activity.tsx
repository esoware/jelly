import { keepPreviousData, useInfiniteQuery, useQuery } from "@tanstack/react-query"
import { useVirtualizer } from "@tanstack/react-virtual"
import { useCallback, useEffect, useMemo, useRef, useState, useSyncExternalStore } from "react"
import type { ReactNode } from "react"

import { SearchInput } from "@/features/wallet/contacts.tsx"
import {
    ConfirmationMark,
    TxAmount,
    TxDetailDialog,
    useTxFiat,
} from "@/features/wallet/tx-detail.tsx"
import type {
    AddressRecord,
    AssetId,
    ChainId,
    TxDirection,
    TxEntry,
    TxQuery,
} from "@/ipc/bindings.gen.ts"
import { assetChain, assetFromKey, assetKey, assetSymbol } from "@/lib/chain.ts"
import { HISTORICAL_PRICE_NOTICE } from "@/lib/fiat.ts"
import { formatClock, formatTimestamp, startOfDayMs } from "@/lib/format.ts"
import {
    DIRECTION_PARTIES,
    DIRECTION_TITLES,
    TX_DIRECTIONS,
    UNSEEN_LABEL,
    hasNotRun,
    isBalanceChange,
    isPendingSend,
    isTxDirection,
    outcomeLabel,
    partyName,
    txListEntries,
    txProgress,
    txTitle,
} from "@/lib/tx.ts"
import { addressQueries } from "@/query/address.ts"
import { chainQueries } from "@/query/chain.ts"
import { useVisibleAssets } from "@/query/token.ts"
import { txPageQuery, txQueries } from "@/query/tx.ts"
import { useAssetSymbol } from "@/store.ts"
import { Button } from "@/ui/button.tsx"
import { useDialogPayload } from "@/ui/dialog.tsx"
import { Icon } from "@/ui/icon.tsx"
import type { IconName } from "@/ui/icon.tsx"
import { Menu, MenuPopup, MenuRadioGroup, MenuRadioItem, MenuTrigger } from "@/ui/menu.tsx"
import { MiddleTruncate } from "@/ui/middle-truncate.tsx"
import { Panel, PanelBody, PanelHeader } from "@/ui/panel.tsx"
import { Row } from "@/ui/row.tsx"
import { Spinner } from "@/ui/spinner.tsx"
import { useSettled } from "@/ui/use-settled.ts"
import { AddressOption } from "@/widgets/address.tsx"
import { FiatValue } from "@/widgets/amounts.tsx"
import { ListStatus } from "@/widgets/list-status.tsx"
import type { ListState } from "@/widgets/list-status.tsx"
import { AssetLogo } from "@/widgets/logos.tsx"

type TxFilter = Pick<TxQuery, "asset" | "addressId" | "direction">

const NO_TX_FILTER: TxFilter = { asset: null, addressId: null, direction: null }

function isTxFiltered(filter: TxFilter): boolean {
    return filter.asset !== null || filter.addressId !== null || filter.direction !== null
}

interface TxStream {
    state: ListState
    rows: readonly TxEntry[]
    canLoadMore: boolean
    isLoadingMore: boolean
    loadMore: () => void
}

const REFRESH_MS = 60_000
const SEARCH_GC_MS = 60_000

function isSettled(row: TxEntry): boolean {
    return (
        (hasNotRun(row) && !row.isUnseen) ||
        isBalanceChange(row) ||
        txProgress(assetChain(row.asset), row.confirmations) === "confirmed"
    )
}

function useTxStream(chain: ChainId | null, filter: TxFilter, search: string): TxStream {
    const query = useInfiniteQuery({
        ...txQueries.stream(txPageQuery({ chain, ...filter, search: search || null })),
        gcTime: search === "" ? Number.POSITIVE_INFINITY : SEARCH_GC_MS,
        placeholderData: keepPreviousData,
        refetchInterval: ({ state }) => {
            const isFinal =
                state.error === null &&
                state.data?.pages.every((page) => page.rows.every((row) => isSettled(row))) === true
            return isFinal ? false : REFRESH_MS
        },
        select: (data) => data.pages.flatMap((page) => page.rows),
    })

    return {
        state: query,
        rows: query.data ?? [],
        canLoadMore: query.hasNextPage,
        isLoadingMore: query.isFetchingNextPage,
        loadMore: () => {
            if (query.hasNextPage && !query.isFetchingNextPage) {
                void query.fetchNextPage()
            }
        },
    }
}

const ANY = "any"

interface Choice {
    value: string
    label: ReactNode
}

const DIRECTION_CHOICES: readonly Choice[] = TX_DIRECTIONS.map((direction) => ({
    value: direction,
    label: DIRECTION_TITLES[direction],
}))

interface ClearChipProps {
    label: ReactNode
    onClear: () => void
}

function ClearChip({ label, onClear }: ClearChipProps) {
    return (
        <Button variant="subtle" size="xs" className="pr-1" onClick={onClear}>
            {label}
            <Icon name="close" />
        </Button>
    )
}

interface AssetChipProps {
    asset: AssetId
    onClear: () => void
}

function AssetChip({ asset, onClear }: AssetChipProps) {
    return <ClearChip label={useAssetSymbol(asset)} onClear={onClear} />
}

interface FilterGroupProps {
    label: string
    anyLabel: string
    value: string
    choices: readonly Choice[]
    onValueChange: (value: string) => void
}

function FilterGroup({ label, anyLabel, value, choices, onValueChange }: FilterGroupProps) {
    return (
        <MenuRadioGroup label={label} value={value} onValueChange={onValueChange}>
            <MenuRadioItem value={ANY} shouldStayOpen>
                {anyLabel}
            </MenuRadioItem>
            {choices.map((entry) => (
                <MenuRadioItem key={entry.value} value={entry.value} shouldStayOpen>
                    {entry.label}
                </MenuRadioItem>
            ))}
        </MenuRadioGroup>
    )
}

interface FilterMenuProps {
    chain: ChainId
    addresses: readonly AddressRecord[]
    filter: TxFilter
    onFilterChange: (filter: TxFilter) => void
}

function FilterMenu({ chain, addresses, filter, onFilterChange }: FilterMenuProps) {
    const assetChoices = useVisibleAssets(chain).map((asset) => ({
        value: assetKey(asset),
        label: assetSymbol(asset),
    }))
    const addressChoices = addresses.map((row) => ({
        value: String(row.id),
        label: <AddressOption row={row} className="max-w-64 text-caption" />,
    }))
    const chosenAddress = addresses.find((row) => row.id === filter.addressId) ?? null

    function update(patch: Partial<TxFilter>): void {
        onFilterChange({ ...filter, ...patch })
    }

    return (
        <>
            {filter.direction === null ? null : (
                <ClearChip
                    label={DIRECTION_TITLES[filter.direction]}
                    onClear={() => {
                        update({ direction: null })
                    }}
                />
            )}
            {filter.asset === null ? null : (
                <AssetChip
                    asset={filter.asset}
                    onClear={() => {
                        update({ asset: null })
                    }}
                />
            )}
            {chosenAddress === null ? null : (
                <ClearChip
                    label={<AddressOption row={chosenAddress} className="max-w-48" />}
                    onClear={() => {
                        update({ addressId: null })
                    }}
                />
            )}
            <Menu>
                <MenuTrigger
                    render={
                        <Button
                            variant={isTxFiltered(filter) ? "secondary" : "ghost"}
                            size="icon-sm"
                        />
                    }
                >
                    <Icon name="filter" />
                </MenuTrigger>
                <MenuPopup align="end">
                    <FilterGroup
                        label="Direction"
                        anyLabel="Any direction"
                        value={filter.direction ?? ANY}
                        choices={DIRECTION_CHOICES}
                        onValueChange={(next) => {
                            update({ direction: isTxDirection(next) ? next : null })
                        }}
                    />
                    {assetChoices.length > 1 ? (
                        <FilterGroup
                            label="Asset"
                            anyLabel="All assets"
                            value={filter.asset === null ? ANY : assetKey(filter.asset)}
                            choices={assetChoices}
                            onValueChange={(next) => {
                                update({ asset: next === ANY ? null : assetFromKey(next) })
                            }}
                        />
                    ) : null}
                    {addressChoices.length > 1 ? (
                        <FilterGroup
                            label="Address"
                            anyLabel="All addresses"
                            value={filter.addressId === null ? ANY : String(filter.addressId)}
                            choices={addressChoices}
                            onValueChange={(next) => {
                                update({ addressId: next === ANY ? null : Number(next) })
                            }}
                        />
                    ) : null}
                </MenuPopup>
            </Menu>
        </>
    )
}

interface TxFiatProps {
    row: TxEntry
    className?: string | undefined
}

function TxFiat({ row, className }: TxFiatProps) {
    const fiat = useTxFiat(row)
    const value = fiat.historicalValue ?? fiat.currentValue
    const isHistorical = fiat.historicalValue !== null

    if (value === null) {
        return null
    }

    return (
        <FiatValue
            value={value}
            currency={fiat.currency}
            isStale={!isHistorical && fiat.isCurrentStale}
            notice={isHistorical ? HISTORICAL_PRICE_NOTICE : undefined}
            isSigned={row.direction !== "self"}
            className={className}
        />
    )
}

const DIRECTION_GLYPHS: Record<TxDirection, IconName> = {
    incoming: "receive",
    outgoing: "send",
    self: "self",
}

interface TxRowProps {
    row: TxEntry
    shouldShowChain: boolean
    onOpen: (row: TxEntry) => void
}

function TxRow({ row, shouldShowChain, onOpen }: TxRowProps) {
    const symbol = useAssetSymbol(row.asset)
    const outcomeText = outcomeLabel(row)
    const name = partyName(row.party)
    const formatTime = isPendingSend(row) ? formatTimestamp : formatClock
    return (
        <Row
            render={<button type="button" />}
            onClick={() => {
                onOpen(row)
            }}
        >
            <span className="relative shrink-0">
                <span
                    data-direction={row.direction}
                    className="flex size-8 items-center justify-center rounded-full data-[direction=incoming]:bg-ok-subtle data-[direction=incoming]:text-ok data-[direction=outgoing]:bg-danger-subtle data-[direction=outgoing]:text-danger data-[direction=self]:bg-surface data-[direction=self]:text-fg-muted [&_svg]:size-icon-md"
                >
                    <Icon name={DIRECTION_GLYPHS[row.direction]} />
                </span>
                {shouldShowChain || row.asset.kind === "token" ? (
                    <AssetLogo
                        asset={row.asset}
                        shouldShowChain
                        className="absolute -right-1 -bottom-1"
                    />
                ) : null}
            </span>
            <span className="flex min-w-0 flex-1 flex-col">
                <span className="text-body">{txTitle(row, symbol, shouldShowChain)}</span>
                <span className="flex min-w-0 items-center gap-2 text-caption text-fg-faint">
                    <span className="flex shrink-0 items-center gap-1.5 tabular-nums empty:hidden">
                        {row.isUnseen ? <span className="text-warn">{UNSEEN_LABEL}</span> : null}
                        {outcomeText === null && !isBalanceChange(row) ? (
                            <ConfirmationMark
                                chain={assetChain(row.asset)}
                                confirmations={row.confirmations}
                            />
                        ) : (
                            <span
                                data-outcome={row.outcome}
                                className="data-[outcome=failed]:text-danger"
                            >
                                {outcomeText}
                            </span>
                        )}
                        {row.timestampUnixSecs === null ? null : formatTime(row.timestampUnixSecs)}
                    </span>
                    {row.counterparty === null ? null : (
                        <span className="flex min-w-0 items-center gap-1">
                            {DIRECTION_PARTIES[row.direction]}
                            {name === null ? (
                                <MiddleTruncate value={row.counterparty} />
                            ) : (
                                <span className="truncate">{name}</span>
                            )}
                        </span>
                    )}
                </span>
            </span>
            <span className="flex shrink-0 flex-col items-end text-body">
                <TxAmount row={row} />
                <TxFiat row={row} className="text-caption text-fg-faint" />
            </span>
        </Row>
    )
}

const HEADING_HEIGHT_PX = 28
const ROW_HEIGHT_PX = 48
const OVERSCAN = 8

const DAY_CHECK_MS = 60_000

function subscribeToClock(onTick: () => void): () => void {
    const handle = setInterval(onTick, DAY_CHECK_MS)
    return () => {
        clearInterval(handle)
    }
}

interface TxDayListProps {
    rows: readonly TxEntry[]
    scrollElement: HTMLElement | null
    shouldShowChain: boolean
    onOpen: (row: TxEntry) => void
}

function TxDayList({ rows, scrollElement, shouldShowChain, onOpen }: TxDayListProps) {
    const todayMs = useSyncExternalStore(subscribeToClock, () => startOfDayMs(new Date()))
    const entries = useMemo(() => txListEntries(rows, new Date(todayMs)), [rows, todayMs])
    const itemKey = useCallback((index: number) => entries[index]?.key ?? index, [entries])
    // oxlint-disable-next-line react/incompatible-library -- The compiler skips this component, so entries and itemKey are memoized by hand.
    const virtualizer = useVirtualizer({
        count: entries.length,
        getScrollElement: () => scrollElement,
        estimateSize: (index) =>
            entries[index]?.kind === "day" ? HEADING_HEIGHT_PX : ROW_HEIGHT_PX,
        getItemKey: itemKey,
        overscan: OVERSCAN,
    })
    const items = virtualizer.getVirtualItems()

    return (
        <div className="relative w-full" style={{ height: virtualizer.getTotalSize() }}>
            <div
                className="absolute top-0 left-0 w-full"
                style={{ transform: `translateY(${String(items[0]?.start ?? 0)}px)` }}
            >
                {items.map((item) => {
                    const entry = entries[item.index]
                    if (entry === undefined) {
                        return null
                    }
                    return (
                        <div
                            key={item.key}
                            data-index={item.index}
                            ref={virtualizer.measureElement}
                        >
                            {entry.kind === "day" ? (
                                <h3 className="px-2 pt-2 pb-1 text-caption font-medium text-fg-faint">
                                    {entry.label}
                                </h3>
                            ) : (
                                <TxRow
                                    row={entry.row}
                                    shouldShowChain={shouldShowChain}
                                    onOpen={onOpen}
                                />
                            )}
                        </div>
                    )
                })}
            </div>
        </div>
    )
}

const SKELETON_ROWS = 4
const SEARCH_DELAY_MS = 300

interface ActivityListProps {
    chain: ChainId | null
    filter?: TxFilter | undefined
    search: string
    emptyAction?: ReactNode
}

export function ActivityList({
    chain,
    filter = NO_TX_FILTER,
    search,
    emptyAction,
}: ActivityListProps) {
    const detail = useDialogPayload<TxEntry>()
    const { show: handleOpen } = detail
    const term = useSettled(search.trim(), SEARCH_DELAY_MS)
    const feed = useTxStream(chain, filter, term)
    const [scrollArea, setScrollArea] = useState<HTMLDivElement | null>(null)
    const sentinelRef = useRef<HTMLDivElement>(null)
    const { canLoadMore, loadMore } = feed

    useEffect(() => {
        const node = sentinelRef.current
        if (node === null || !canLoadMore) {
            return
        }
        const observer = new IntersectionObserver((entries) => {
            if (entries.some((entry) => entry.isIntersecting)) {
                loadMore()
            }
        })
        observer.observe(node)
        return () => {
            observer.disconnect()
        }
    }, [canLoadMore, loadMore])

    const isFiltered = term !== "" || isTxFiltered(filter)
    const loadingChains = useQuery(chainQueries.loading()).data ?? {}
    const isLoading =
        chain === null ? Object.keys(loadingChains).length > 0 : Object.hasOwn(loadingChains, chain)
    const blocksLeft = chain === null ? null : loadingChains[chain]
    const loadingText =
        typeof blocksLeft === "number"
            ? `Still loading, with ${blocksLeft.toLocaleString("en-US")} blocks left to scan.`
            : "Some activity is still loading."
    let emptyTitle = "No transactions yet"
    let emptyDescription = "Receive something and it will show up here."
    if (isFiltered) {
        emptyTitle = "No transactions match"
        emptyDescription = isLoading
            ? loadingText
            : "Search by name, address, or transaction ID, or remove a filter."
    } else if (isLoading) {
        emptyTitle = "Loading activity"
        emptyDescription = loadingText
    }

    return (
        <>
            <PanelBody ref={setScrollArea}>
                <ListStatus
                    state={feed.state}
                    isEmpty={feed.rows.length === 0}
                    errorTitle="Could not load the activity"
                    emptyTitle={emptyTitle}
                    emptyDescription={emptyDescription}
                    emptyAction={isFiltered ? undefined : emptyAction}
                    skeletonRowCount={SKELETON_ROWS}
                >
                    <TxDayList
                        rows={feed.rows}
                        scrollElement={scrollArea}
                        shouldShowChain={chain === null}
                        onOpen={handleOpen}
                    />
                    <div
                        ref={sentinelRef}
                        className="flex h-10 items-center justify-center text-caption text-fg-faint"
                    >
                        {feed.isLoadingMore ? <Spinner /> : null}
                        {isLoading && !canLoadMore ? loadingText : null}
                    </div>
                </ListStatus>
            </PanelBody>

            <TxDetailDialog
                key={detail.key}
                {...detail.props}
                row={detail.payload}
                addressId={filter.addressId}
                shouldNameNative={chain === null}
            />
        </>
    )
}

interface ActivityPanelProps {
    chain: ChainId
    onReceive: () => void
}

export function ActivityPanel({ chain, onReceive }: ActivityPanelProps) {
    const [chosenFilter, setChosenFilter] = useState<TxFilter>(NO_TX_FILTER)
    const [search, setSearch] = useState("")
    const addresses = useQuery(addressQueries.list(chain))
    const isChosenAddressGone =
        chosenFilter.addressId !== null &&
        addresses.data !== undefined &&
        !addresses.data.some((row) => row.id === chosenFilter.addressId)
    const filter = isChosenAddressGone ? { ...chosenFilter, addressId: null } : chosenFilter

    return (
        <Panel className="min-w-0 flex-1">
            <PanelHeader
                title="Activity"
                actions={
                    <>
                        <SearchInput value={search} onValueChange={setSearch} />
                        <FilterMenu
                            chain={chain}
                            addresses={addresses.data ?? []}
                            filter={filter}
                            onFilterChange={setChosenFilter}
                        />
                    </>
                }
            />
            <ActivityList
                chain={chain}
                filter={filter}
                search={search}
                emptyAction={
                    <Button size="sm" variant="secondary" onClick={onReceive}>
                        <Icon name="receive" />
                        Receive
                    </Button>
                }
            />
        </Panel>
    )
}
