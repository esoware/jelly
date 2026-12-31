import { useQuery, useSuspenseQuery } from "@tanstack/react-query"
import { Link, useNavigate } from "@tanstack/react-router"
import { useState } from "react"

import { ActivityList } from "@/features/wallet/activity.tsx"
import { SearchInput } from "@/features/wallet/contacts.tsx"
import { AllocationMark, Donut, allocationSlices } from "@/features/wallet/donut.tsx"
import {
    HeroFigure,
    HeroLogo,
    HeroPanel,
    HeroPanelFigures,
    HeroPanelTop,
    StaleMark,
    useSetShownAsset,
} from "@/features/wallet/layout.tsx"
import type { AssetId, FiatCurrency } from "@/ipc/bindings.gen.ts"
import { assetChain, assetFromKey, assetKey, assetName, chainName } from "@/lib/chain.ts"
import { formatFiat } from "@/lib/fiat.ts"
import { NONE } from "@/lib/format.ts"
import { allocate, formatShare } from "@/lib/portfolio.ts"
import type { Allocation, AssetValue } from "@/lib/portfolio.ts"
import { chainQueries } from "@/query/chain.ts"
import { useHasUnreadBalances, useHoldings } from "@/query/money.ts"
import { settingQueries } from "@/query/setting.ts"
import { usePrices } from "@/store.ts"
import { EmptyState } from "@/ui/empty-state.tsx"
import { Panel, PanelBody, PanelHeader } from "@/ui/panel.tsx"
import { Row } from "@/ui/row.tsx"
import { Segmented } from "@/ui/segmented.tsx"
import { CryptoAmount, FiatValue } from "@/widgets/amounts.tsx"
import { AssetLogo, ChainLogo } from "@/widgets/logos.tsx"

const LONG_FIGURE_CHARS = 15

function isUnvalued(allocation: Allocation): boolean {
    return allocation.assets.length > 0 && allocation.total === 0n && allocation.hasUnpriced
}

function priceNote(allocation: Allocation, isPriceFeedEnabled: boolean): string | null {
    if (!allocation.hasUnpriced) {
        return null
    }
    if (!isUnvalued(allocation)) {
        return "Some holdings have no price."
    }
    return isPriceFeedEnabled
        ? "Values appear once prices arrive."
        : "Turn on prices in settings to see values."
}

function emptyTitle(hasUnread: boolean): string {
    return hasUnread ? "Balances have not loaded yet" : "No holdings yet"
}

interface SummaryPanelProps {
    allocation: Allocation
    hasUnread: boolean
    isPriceFeedEnabled: boolean
}

function SummaryPanel({ allocation, hasUnread, isPriceFeedEnabled }: SummaryPanelProps) {
    const hasStaleChain = (useQuery(chainQueries.stale()).data ?? []).length > 0
    const isEmpty = allocation.assets.length === 0
    const isKnown = !isUnvalued(allocation) && !(isEmpty && hasUnread)
    const text = isKnown ? formatFiat(allocation.total, allocation.currency) : NONE
    const chainCount = new Set(allocation.assets.map((entry) => assetChain(entry.asset))).size
    const note = priceNote(allocation, isPriceFeedEnabled)

    return (
        <HeroPanel>
            <HeroPanelTop>
                <HeroLogo chain={null}>
                    <AllocationMark allocation={allocation} className="size-8" />
                </HeroLogo>
                <span className="text-title">Portfolio</span>
            </HeroPanelTop>
            <HeroPanelFigures>
                <HeroFigure isLong={text.length > LONG_FIGURE_CHARS}>
                    {isKnown ? (
                        <FiatValue
                            value={allocation.total}
                            currency={allocation.currency}
                            isStale={allocation.isStale || hasStaleChain}
                            notice={hasStaleChain ? "Some balances are not up to date." : undefined}
                        />
                    ) : (
                        <span className="text-fg-faint">{text}</span>
                    )}
                </HeroFigure>
                <span className="text-body text-fg-muted">
                    {isEmpty
                        ? emptyTitle(hasUnread)
                        : `Held on ${String(chainCount)} chain${chainCount === 1 ? "" : "s"}`}
                </span>
                {note === null ? null : <span className="text-caption text-fg-faint">{note}</span>}
            </HeroPanelFigures>
        </HeroPanel>
    )
}

interface HoldingRowProps {
    entry: AssetValue
    total: bigint
    currency: FiatCurrency
    isActive: boolean
    onActiveChange: (key: string | null) => void
    onSelect: (asset: AssetId) => void
}

function HoldingRow({
    entry,
    total,
    currency,
    isActive,
    onActiveChange,
    onSelect,
}: HoldingRowProps) {
    const { asset } = entry
    const chain = assetChain(asset)
    const key = assetKey(asset)

    return (
        <Row
            render={<Link to="/wallet/$chain" params={{ chain }} />}
            isActive={isActive}
            onClick={() => {
                onSelect(asset)
            }}
            onPointerEnter={() => {
                onActiveChange(key)
            }}
            onPointerLeave={() => {
                onActiveChange(null)
            }}
            onFocus={() => {
                onActiveChange(key)
            }}
            onBlur={() => {
                onActiveChange(null)
            }}
        >
            <AssetLogo asset={asset} shouldShowChain className="size-8" />
            <span className="flex min-w-0 flex-1 flex-col">
                <span className="flex items-baseline justify-between gap-2">
                    <span className="flex min-w-0 items-center gap-1 text-body">
                        <span className="truncate">{assetName(asset)}</span>
                        <StaleMark chain={chain} />
                    </span>
                    {entry.isPriced ? (
                        <FiatValue
                            value={entry.value}
                            currency={currency}
                            isStale={entry.isStale}
                            className="shrink-0 text-body"
                        />
                    ) : (
                        <span className="shrink-0 text-body">No price</span>
                    )}
                </span>
                <span className="flex items-baseline justify-between gap-2">
                    <CryptoAmount
                        amount={entry.amount}
                        asset={asset}
                        isCompact
                        className="min-w-0 text-caption text-fg-faint"
                    />
                    <span className="shrink-0 text-caption text-fg-muted tabular-nums">
                        {entry.isPriced ? formatShare(entry.value, total) : NONE}
                    </span>
                </span>
            </span>
        </Row>
    )
}

interface HoldingsPanelProps {
    allocation: Allocation
    hasUnread: boolean
    activeKey: string | null
    onActiveChange: (key: string | null) => void
    onSelect: (asset: AssetId) => void
}

function HoldingsPanel({
    allocation,
    hasUnread,
    activeKey,
    onActiveChange,
    onSelect,
}: HoldingsPanelProps) {
    return (
        <Panel className="flex-1">
            <PanelHeader title="Holdings" count={allocation.assets.length} />
            <PanelBody>
                {allocation.assets.length === 0 ? (
                    <EmptyState
                        isCompact
                        title={emptyTitle(hasUnread)}
                        description={
                            hasUnread
                                ? "Your coins will show up here."
                                : "Jelly sees only what your addresses hold. Open each chain you use and add an address."
                        }
                    />
                ) : (
                    allocation.assets.map((entry) => (
                        <HoldingRow
                            key={assetKey(entry.asset)}
                            entry={entry}
                            total={allocation.total}
                            currency={allocation.currency}
                            isActive={assetKey(entry.asset) === activeKey}
                            onActiveChange={onActiveChange}
                            onSelect={onSelect}
                        />
                    ))
                )}
            </PanelBody>
        </Panel>
    )
}

function emptyWheelLabel(
    allocation: Allocation,
    hasUnread: boolean,
    isPriceFeedEnabled: boolean,
): string {
    if (allocation.assets.length === 0) {
        return emptyTitle(hasUnread)
    }
    return isPriceFeedEnabled ? "No prices yet" : "Prices are off"
}

interface AllocationStageProps {
    allocation: Allocation
    hasUnread: boolean
    activeKey: string | null
    onActiveChange: (key: string | null) => void
    onSelect: (asset: AssetId) => void
    isPriceFeedEnabled: boolean
}

function AllocationStage({
    allocation,
    hasUnread,
    activeKey,
    onActiveChange,
    onSelect,
    isPriceFeedEnabled,
}: AllocationStageProps) {
    const navigate = useNavigate()
    const slices = allocationSlices(allocation)
    const focused =
        allocation.assets.find((entry) => assetKey(entry.asset) === activeKey) ??
        allocation.assets.at(0)

    return (
        <div className="@container-size flex min-h-0 flex-1 items-center justify-center px-4 pb-4">
            <Donut
                slices={slices}
                activeId={activeKey}
                onActiveChange={onActiveChange}
                onSelect={(id) => {
                    const asset = assetFromKey(id)
                    if (asset !== null) {
                        onSelect(asset)
                        void navigate({
                            to: "/wallet/$chain",
                            params: { chain: assetChain(asset) },
                        })
                    }
                }}
                className="size-[100cqmin] max-h-88 max-w-88"
            >
                {focused === undefined || isUnvalued(allocation) ? (
                    <span className="mt-2 max-w-3/5 truncate text-body text-fg-muted">
                        {emptyWheelLabel(allocation, hasUnread, isPriceFeedEnabled)}
                    </span>
                ) : (
                    <>
                        <AssetLogo asset={focused.asset} className="mb-2 size-5" />
                        <span className="text-display">
                            {focused.isPriced ? formatShare(focused.value, allocation.total) : NONE}
                        </span>
                        <span className="mt-2 max-w-3/5 truncate text-body text-fg-muted">
                            {assetName(focused.asset)}
                        </span>
                        <span className="mb-1 flex items-center gap-1 text-caption text-fg-faint">
                            <ChainLogo chain={assetChain(focused.asset)} className="size-icon-sm" />
                            {chainName(assetChain(focused.asset))}
                        </span>
                        <span className="text-caption text-fg-faint tabular-nums">
                            {focused.isPriced ? (
                                <FiatValue
                                    value={focused.value}
                                    currency={allocation.currency}
                                    isStale={focused.isStale}
                                />
                            ) : (
                                "No price"
                            )}
                        </span>
                    </>
                )}
            </Donut>
        </div>
    )
}

type Board = "allocation" | "activity"

const BOARDS = [
    { value: "allocation", label: "Allocation" },
    { value: "activity", label: "Activity" },
] as const satisfies readonly { value: Board; label: string }[]

export function PortfolioView() {
    const holdings = useHoldings()
    const prices = usePrices()
    const allocation = allocate(holdings, prices)
    const hasUnread = useHasUnreadBalances()
    const { isPriceFeedEnabled } = useSuspenseQuery(settingQueries.all()).data
    const saveShownAsset = useSetShownAsset()
    const [activeKey, setActiveKey] = useState<string | null>(null)
    const [board, setBoard] = useState<Board>("allocation")
    const [search, setSearch] = useState("")

    function handleSelect(asset: AssetId): void {
        saveShownAsset.mutate(asset)
    }

    return (
        <>
            <div className="flex w-72 shrink-0 flex-col gap-3">
                <SummaryPanel
                    allocation={allocation}
                    hasUnread={hasUnread}
                    isPriceFeedEnabled={isPriceFeedEnabled}
                />
                <HoldingsPanel
                    allocation={allocation}
                    hasUnread={hasUnread}
                    activeKey={activeKey}
                    onActiveChange={setActiveKey}
                    onSelect={handleSelect}
                />
            </div>
            <Panel className="min-w-0 flex-1">
                <PanelHeader
                    actions={
                        board === "activity" ? (
                            <SearchInput value={search} onValueChange={setSearch} />
                        ) : undefined
                    }
                >
                    <Segmented value={board} onValueChange={setBoard} items={BOARDS} />
                </PanelHeader>
                {board === "allocation" ? (
                    <AllocationStage
                        allocation={allocation}
                        hasUnread={hasUnread}
                        activeKey={activeKey}
                        onActiveChange={setActiveKey}
                        onSelect={handleSelect}
                        isPriceFeedEnabled={isPriceFeedEnabled}
                    />
                ) : (
                    <ActivityList chain={null} search={search} />
                )}
            </Panel>
        </>
    )
}
