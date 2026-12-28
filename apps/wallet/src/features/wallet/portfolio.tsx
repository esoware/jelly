import { useQuery, useSuspenseQuery } from "@tanstack/react-query"
import { Link, useNavigate } from "@tanstack/react-router"
import { useState } from "react"

import { ActivityList } from "@/features/wallet/activity.tsx"
import { AddressSearchDialog, AddressSearchNotice } from "@/features/wallet/address-search.tsx"
import { AllocationMark, Donut, allocationSlices } from "@/features/wallet/donut.tsx"
import {
    HeroFigure,
    HeroLogo,
    HeroPanel,
    HeroPanelFigures,
    HeroPanelTop,
    useSetShownAsset,
} from "@/features/wallet/layout.tsx"
import { RecoveryNotice } from "@/features/wallet/recovery.tsx"
import type { AssetId, FiatCurrency, StaleChain } from "@/ipc/bindings.gen.ts"
import { assetChain, assetFromKey, assetKey, assetName, chainName } from "@/lib/chain.ts"
import { describeStaleChain } from "@/lib/failure.ts"
import { formatFiat } from "@/lib/fiat.ts"
import { NONE } from "@/lib/format.ts"
import { allocate, formatShare } from "@/lib/portfolio.ts"
import type { Allocation, AssetValue, BalanceCoverage } from "@/lib/portfolio.ts"
import { chainQueries } from "@/query/chain.ts"
import { useBalanceCoverage, useHoldings } from "@/query/money.ts"
import { settingQueries } from "@/query/setting.ts"
import { useActiveWallet } from "@/query/wallet.ts"
import { usePrices } from "@/store.ts"
import { Button } from "@/ui/button.tsx"
import { Callout } from "@/ui/callout.tsx"
import { useDialogPayload } from "@/ui/dialog.tsx"
import { EmptyState } from "@/ui/empty-state.tsx"
import { Icon } from "@/ui/icon.tsx"
import { Panel, PanelBody, PanelHeader } from "@/ui/panel.tsx"
import { Row } from "@/ui/row.tsx"
import { Segmented } from "@/ui/segmented.tsx"
import { TooltipText } from "@/ui/tooltip.tsx"
import { CryptoAmount, FiatValue } from "@/widgets/amounts.tsx"
import { AssetLogo, ChainLogo } from "@/widgets/logos.tsx"
import { SearchInput } from "@/widgets/search-input.tsx"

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

function hasNothingRead(allocation: Allocation, coverage: BalanceCoverage): boolean {
    return allocation.assets.length === 0 && (coverage === "pending" || coverage === "none")
}

function holdingsLine(chainCount: number, isUnread: boolean): string {
    if (chainCount > 0) {
        return `Held on ${String(chainCount)} chain${chainCount === 1 ? "" : "s"}`
    }
    return isUnread ? "Balances have not loaded yet" : "No holdings yet"
}

const STALE_BALANCES_NOTICE = "Some balances are not up to date."

interface SummaryPanelProps {
    allocation: Allocation
    coverage: BalanceCoverage
    hasStaleChain: boolean
    isPriceFeedEnabled: boolean
}

function SummaryPanel({
    allocation,
    coverage,
    hasStaleChain,
    isPriceFeedEnabled,
}: SummaryPanelProps) {
    const isUnread = hasNothingRead(allocation, coverage)
    const isPartial = !isUnread && (coverage === "none" || coverage === "some")
    const isKnown = !isUnread && !isUnvalued(allocation)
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
                            notice={hasStaleChain ? STALE_BALANCES_NOTICE : undefined}
                        />
                    ) : (
                        <span className="text-fg-faint">{text}</span>
                    )}
                </HeroFigure>
                <span className="text-body text-fg-muted">
                    {holdingsLine(chainCount, isUnread)}
                </span>
                {isPartial ? (
                    <span className="text-caption text-fg-faint">
                        Some balances have not loaded yet.
                    </span>
                ) : null}
                {note === null ? null : <span className="text-caption text-fg-faint">{note}</span>}
            </HeroPanelFigures>
        </HeroPanel>
    )
}

interface HoldingRowProps {
    entry: AssetValue
    stale: StaleChain | undefined
    total: bigint
    currency: FiatCurrency
    isActive: boolean
    onActiveChange: (key: string | null) => void
    onSelect: (asset: AssetId) => void
}

function HoldingRow({
    entry,
    stale,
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
                        {stale === undefined ? null : (
                            <TooltipText
                                content={`Not up to date. ${describeStaleChain(stale)}`}
                                render={<span className="flex shrink-0 text-warn" />}
                            >
                                <Icon name="warning" className="size-icon-sm" />
                            </TooltipText>
                        )}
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

interface EmptyHoldings {
    title: string
    description: string
}

function emptyHoldings(coverage: BalanceCoverage): EmptyHoldings {
    switch (coverage) {
        case "pending":
        case "none": {
            return {
                title: "Loading balances",
                description: "Holdings will show up here as they load.",
            }
        }
        case "no_addresses": {
            return {
                title: "No addresses yet",
                description:
                    "Jelly sees only what your addresses hold. Create an address on each chain you use, or find those your seed phrase already used.",
            }
        }
        case "some":
        case "all": {
            return {
                title: "No holdings yet",
                description: "Receive coins and they will show up here.",
            }
        }
    }
}

function BackupNotice() {
    const navigate = useNavigate()
    const { wallet } = useActiveWallet()
    if (wallet === null || wallet.isBackedUp) {
        return null
    }
    return (
        <div className="mb-2 flex flex-col gap-2">
            <Callout tone="warn" heading="Back up your seed phrase">
                It is the only way back to this wallet if this computer is lost or reset. Export it
                in Security settings and write it on paper.
            </Callout>
            <Button
                variant="secondary"
                size="sm"
                onClick={() => {
                    void navigate({ to: "/settings/security" })
                }}
            >
                Open Security settings
            </Button>
        </div>
    )
}

interface HoldingsPanelProps {
    allocation: Allocation
    staleChains: readonly StaleChain[]
    coverage: BalanceCoverage
    activeKey: string | null
    onActiveChange: (key: string | null) => void
    onSelect: (asset: AssetId) => void
}

function HoldingsPanel({
    allocation,
    staleChains,
    coverage,
    activeKey,
    onActiveChange,
    onSelect,
}: HoldingsPanelProps) {
    const enabledChains = useSuspenseQuery(chainQueries.enabled()).data
    const searchDialog = useDialogPayload<"search">()

    return (
        <Panel className="flex-1">
            <PanelHeader title="Holdings" count={allocation.assets.length} />
            <PanelBody>
                <BackupNotice />
                <RecoveryNotice />
                <AddressSearchNotice
                    chains={enabledChains}
                    onOpen={() => {
                        searchDialog.show("search")
                    }}
                />
                {allocation.assets.length === 0 ? (
                    <EmptyState isCompact {...emptyHoldings(coverage)} />
                ) : (
                    allocation.assets.map((entry) => (
                        <HoldingRow
                            key={assetKey(entry.asset)}
                            entry={entry}
                            stale={staleChains.find(
                                (stale) => stale.chain === assetChain(entry.asset),
                            )}
                            total={allocation.total}
                            currency={allocation.currency}
                            isActive={assetKey(entry.asset) === activeKey}
                            onActiveChange={onActiveChange}
                            onSelect={onSelect}
                        />
                    ))
                )}
            </PanelBody>

            {searchDialog.payload === null ? null : (
                <AddressSearchDialog
                    key={searchDialog.key}
                    {...searchDialog.props}
                    chains={enabledChains}
                />
            )}
        </Panel>
    )
}

function emptyWheelLabel(
    allocation: Allocation,
    isUnread: boolean,
    isPriceFeedEnabled: boolean,
): string {
    if (allocation.assets.length === 0) {
        return isUnread ? "Loading balances" : "No holdings yet"
    }
    return isPriceFeedEnabled ? "No prices yet" : "Prices are off"
}

interface AllocationStageProps {
    allocation: Allocation
    isUnread: boolean
    activeKey: string | null
    onActiveChange: (key: string | null) => void
    onSelect: (asset: AssetId) => void
    isPriceFeedEnabled: boolean
}

function AllocationStage({
    allocation,
    isUnread,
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
                        {emptyWheelLabel(allocation, isUnread, isPriceFeedEnabled)}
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
    const coverage = useBalanceCoverage(holdings.map((entry) => entry.chain))
    const isUnread = hasNothingRead(allocation, coverage)
    const staleChains = useQuery(chainQueries.stale()).data ?? []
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
                    coverage={coverage}
                    hasStaleChain={staleChains.length > 0}
                    isPriceFeedEnabled={isPriceFeedEnabled}
                />
                <HoldingsPanel
                    allocation={allocation}
                    staleChains={staleChains}
                    coverage={coverage}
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
                        isUnread={isUnread}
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
