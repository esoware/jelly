import { useQuery, useSuspenseQuery } from "@tanstack/react-query"
import { useParams } from "@tanstack/react-router"
import { useState } from "react"

import { ActivityPanel } from "@/features/wallet/activity.tsx"
import { AddressesPanel } from "@/features/wallet/addresses.tsx"
import {
    HeroFigure,
    HeroLogo,
    HeroPanel,
    HeroPanelFigures,
    HeroPanelTop,
    useSetShownAsset,
} from "@/features/wallet/layout.tsx"
import { CHART_RANGES } from "@/features/wallet/price-scale.ts"
import type { ChartRange } from "@/features/wallet/price-scale.ts"
import { PricePanel } from "@/features/wallet/price.tsx"
import { ReceiveDialog } from "@/features/wallet/receive.tsx"
import { SendDialog } from "@/features/wallet/send.tsx"
import { TokenMenu } from "@/features/wallet/token-menu.tsx"
import type { AssetId } from "@/ipc/bindings.gen.ts"
import { formatAmount, isZeroAmount } from "@/lib/amount.ts"
import {
    assetDecimals,
    assetName,
    assetSymbol,
    chainMeta,
    chainName,
    customToken,
    shownAsset,
} from "@/lib/chain.ts"
import { describeStaleChain } from "@/lib/failure.ts"
import { HELD_COPY, positionOf } from "@/lib/portfolio.ts"
import type { Holdings } from "@/lib/portfolio.ts"
import { chainQueries } from "@/query/chain.ts"
import { useBalanceCoverage, useHoldings, usePriceChartPrefetch } from "@/query/money.ts"
import { settingQueries } from "@/query/setting.ts"
import { useVisibleAssets } from "@/query/token.ts"
import { accentStyle } from "@/ui/accent-style.ts"
import { Button } from "@/ui/button.tsx"
import { Icon } from "@/ui/icon.tsx"
import { TooltipText } from "@/ui/tooltip.tsx"
import { CryptoAmount, FiatAmount } from "@/widgets/amounts.tsx"
import { AssetMenu } from "@/widgets/asset-menu.tsx"
import { AssetLogo, ChainLogo, assetColors } from "@/widgets/logos.tsx"

const LONG_FIGURE_CHARS = 11

interface BalancePanelProps {
    holdings: Holdings
    asset: AssetId
    assets: readonly AssetId[]
    onAssetChange: (asset: AssetId) => void
    onAssetMenuOpenChange: (isOpen: boolean) => void
    onSend: () => void
    onReceive: () => void
}

function BalancePanel({
    holdings,
    asset,
    assets,
    onAssetChange,
    onAssetMenuOpenChange,
    onSend,
    onReceive,
}: BalancePanelProps) {
    const { chain } = holdings
    const coverage = useBalanceCoverage([chain])
    const stale = useQuery(chainQueries.stale()).data?.find((entry) => entry.chain === chain)
    const position = positionOf(holdings, asset)
    const amount = coverage === "none" && isZeroAmount(position.amount) ? null : position.amount
    const text = formatAmount(amount, assetDecimals(asset))

    return (
        <HeroPanel style={accentStyle(assetColors(asset).color)} className="transition-colors">
            <HeroPanelTop>
                <HeroLogo chain={chain}>
                    <AssetLogo asset={asset} className="size-8" />
                </HeroLogo>
                <div className="flex min-w-0 flex-1 flex-col">
                    <span className="truncate text-title">{assetName(asset)}</span>
                    <span className="flex min-w-0 items-center gap-1 text-caption text-fg-muted">
                        On
                        <ChainLogo chain={chain} className="size-icon-sm" />
                        <span className="truncate">{chainName(chain)}</span>
                    </span>
                </div>
                {chainMeta(chain).hasTokens ? (
                    <AssetMenu
                        assets={assets}
                        asset={asset}
                        onAssetChange={onAssetChange}
                        onOpenChange={onAssetMenuOpenChange}
                        amountFor={(option) => positionOf(holdings, option).amount}
                        manage={<TokenMenu chain={chain} />}
                        trigger={
                            <Button variant="ghost" size="icon-sm">
                                <Icon name="switch" />
                            </Button>
                        }
                    />
                ) : null}
            </HeroPanelTop>

            <HeroPanelFigures>
                <p className="flex min-w-0 items-baseline gap-2">
                    <HeroFigure isLong={text.length > LONG_FIGURE_CHARS}>{text}</HeroFigure>
                    <span className="text-body text-fg-muted">{assetSymbol(asset)}</span>
                </p>
                <FiatAmount
                    amount={amount}
                    asset={asset}
                    className="text-body not-data-[stale=true]:text-fg-muted"
                />
                {position.held.map((entry) => (
                    <TooltipText
                        key={entry.reason}
                        content={HELD_COPY[entry.reason].explanation}
                        render={<span className="self-start text-caption text-fg-muted" />}
                    >
                        <CryptoAmount amount={entry.amount} asset={asset} />
                        {` ${HELD_COPY[entry.reason].label}`}
                    </TooltipText>
                ))}
                {stale === undefined ? null : (
                    <TooltipText
                        content={describeStaleChain(stale)}
                        render={<span className="self-start text-caption text-warn" />}
                    >
                        Not up to date
                    </TooltipText>
                )}
                {coverage === "none" || coverage === "some" ? (
                    <span className="text-caption text-fg-faint">
                        {amount === null
                            ? "The balance has not loaded yet."
                            : "Some balances have not loaded yet."}
                    </span>
                ) : null}
            </HeroPanelFigures>

            <div className="flex gap-2">
                <Button variant="secondary" className="flex-1" onClick={onReceive}>
                    <Icon name="receive" />
                    Receive
                </Button>
                <Button className="flex-1" onClick={onSend}>
                    <Icon name="send" />
                    Send
                </Button>
            </div>
        </HeroPanel>
    )
}

type Action = "send" | "receive" | null

export function ChainView() {
    const { chain } = useParams({ from: "/_unlocked/wallet/$chain" })
    const holdings = useHoldings().find((entry) => entry.chain === chain)
    const settings = useSuspenseQuery(settingQueries.all())
    const [action, setAction] = useState<Action>(null)
    const [range, setRange] = useState<ChartRange>("1d")
    const prefetchCharts = usePriceChartPrefetch(chain)
    const saveShownAsset = useSetShownAsset()
    const assets = useVisibleAssets(chain)

    if (holdings === undefined) {
        return null
    }

    const asset = shownAsset(chain, settings.data.shownTokens, assets)
    const isChartShown =
        settings.data.isPriceFeedEnabled &&
        settings.data.isPriceChartEnabled &&
        customToken(asset) === null

    function handleAssetMenuOpenChange(isMenuOpen: boolean): void {
        if (isMenuOpen && isChartShown) {
            prefetchCharts(CHART_RANGES[range].interval)
        }
    }

    function handleReceive(): void {
        setAction("receive")
    }

    function handleOpenChange(isOpen: boolean): void {
        if (!isOpen) {
            setAction(null)
        }
    }

    return (
        <>
            <div className="flex w-72 shrink-0 flex-col gap-3">
                <BalancePanel
                    holdings={holdings}
                    asset={asset}
                    assets={assets}
                    onAssetChange={(next) => {
                        saveShownAsset.mutate(next)
                    }}
                    onAssetMenuOpenChange={handleAssetMenuOpenChange}
                    onSend={() => {
                        setAction("send")
                    }}
                    onReceive={handleReceive}
                />
                <AddressesPanel chain={chain} asset={asset} />
            </div>
            <div className="flex min-w-0 flex-1 flex-col gap-3">
                <ActivityPanel chain={chain} onReceive={handleReceive} />
                {isChartShown ? (
                    <PricePanel asset={asset} range={range} onRangeChange={setRange} />
                ) : null}
            </div>

            <SendDialog
                chain={chain}
                asset={asset}
                open={action === "send"}
                onOpenChange={handleOpenChange}
            />
            <ReceiveDialog
                chain={chain}
                asset={asset}
                open={action === "receive"}
                onOpenChange={handleOpenChange}
            />
        </>
    )
}
