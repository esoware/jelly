import { useQuery } from "@tanstack/react-query"
import { useState } from "react"
import type { ComponentProps, ReactNode } from "react"

import { preparedOf } from "@/features/wallet/send-state.ts"
import type { SendController } from "@/features/wallet/send-state.ts"
import type { PendingTxId, TxPreview, TxWarning, TxWarningKind } from "@/ipc/bindings.gen.ts"
import { ZERO_AMOUNT, addAmounts } from "@/lib/amount.ts"
import { chainMeta, chainName, nativeAsset } from "@/lib/chain.ts"
import { partyName } from "@/lib/tx.ts"
import { addressQueries } from "@/query/address.ts"
import { useFiatCurrency, useFiatValue, useIsFiatStale } from "@/store.ts"
import { Button } from "@/ui/button.tsx"
import { Callout } from "@/ui/callout.tsx"
import { Card } from "@/ui/card.tsx"
import {
    Dialog,
    DialogBody,
    DialogClose,
    DialogDescription,
    DialogFooter,
    DialogFooterNote,
    DialogForm,
    DialogHeader,
    DialogPopup,
    DialogTitle,
} from "@/ui/dialog.tsx"
import { Field } from "@/ui/field.tsx"
import { PasswordInput } from "@/ui/password-input.tsx"
import { AddressList } from "@/widgets/address.tsx"
import { CryptoAmount, FiatAmount, FiatValue } from "@/widgets/amounts.tsx"
import { CopyButton, DetailList, MonoWithCopy } from "@/widgets/copyable.tsx"
import type { DetailRow } from "@/widgets/copyable.tsx"
import { ChainLogo } from "@/widgets/logos.tsx"

interface SourceListProps {
    sources: readonly string[]
}

function SourceList({ sources }: SourceListProps) {
    return (
        <span className="flex flex-col gap-1">
            {sources.map((source) => (
                <span key={source} className="flex items-baseline gap-2">
                    <span className="min-w-0 flex-1 break-all">{source}</span>
                    <CopyButton value={source} />
                </span>
            ))}
        </span>
    )
}

interface SourceLabelProps {
    preview: TxPreview
}

function SourceLabel({ preview }: SourceLabelProps) {
    const addresses = useQuery(addressQueries.list(preview.chain))
    const source = addresses.data?.find((row) => row.address === preview.from.at(0))
    const label = source?.label ?? null
    return preview.from.length === 1 && label !== null ? (
        <span className="wrap-anywhere">{label}</span>
    ) : null
}

function nativeCost(preview: TxPreview): bigint | null {
    return addAmounts(preview.fee, preview.rent ?? ZERO_AMOUNT)
}

interface TotalAmountProps {
    preview: TxPreview
}

function TotalAmount({ preview }: TotalAmountProps) {
    if (preview.asset.kind === "native") {
        return (
            <CryptoAmount
                amount={addAmounts(preview.amount, nativeCost(preview))}
                asset={preview.asset}
            />
        )
    }
    return (
        <>
            <CryptoAmount amount={preview.amount} asset={preview.asset} />
            <span>+</span>
            <CryptoAmount amount={nativeCost(preview)} asset={nativeAsset(preview.chain)} />
        </>
    )
}

interface TotalFiatProps {
    preview: TxPreview
}

function TotalFiat({ preview }: TotalFiatProps) {
    const native = nativeAsset(preview.chain)
    const amountValue = useFiatValue(preview.amount, preview.asset)
    const costValue = useFiatValue(nativeCost(preview), native)
    const currency = useFiatCurrency()
    const isAssetStale = useIsFiatStale(preview.asset)
    const isCostStale = useIsFiatStale(native)
    if (amountValue === null || costValue === null) {
        return null
    }
    return (
        <FiatValue
            value={amountValue + costValue}
            currency={currency}
            isStale={isAssetStale || isCostStale}
            className="text-caption text-fg-faint"
        />
    )
}

interface ReviewRowProps {
    label: string
    children: ReactNode
}

function ReviewRow({ label, children }: ReviewRowProps) {
    return (
        <div className="flex min-w-0 items-center gap-2">
            <span className="text-caption text-fg-faint">{label}</span>
            {children}
        </div>
    )
}

interface ReviewCostProps {
    label: string
    children: ReactNode
}

function ReviewCost({ label, children }: ReviewCostProps) {
    return (
        <span className="flex items-baseline gap-1">
            <span className="text-caption text-fg-faint">{label}</span>
            {children}
        </span>
    )
}

interface DetailsDialogProps {
    open: boolean
    onOpenChange: (open: boolean) => void
    items: readonly DetailRow[]
}

function DetailsDialog({ open, onOpenChange, items }: DetailsDialogProps) {
    return (
        <Dialog open={open} onOpenChange={onOpenChange}>
            <DialogPopup size="lg">
                <DialogHeader>
                    <DialogTitle>Transaction details</DialogTitle>
                </DialogHeader>
                <DialogBody hasFooter={false}>
                    <DetailList items={items} />
                </DialogBody>
            </DialogPopup>
        </Dialog>
    )
}

const WARNING_CALLOUTS = {
    note: { tone: "info", heading: "Good to know" },
    caution: { tone: "warn", heading: "Review before sending" },
    lost_funds: { tone: "danger", heading: "Funds could be lost" },
    missing_memo: { tone: "warn", heading: "Check if a tag or comment is needed" },
    dust_output: { tone: "danger", heading: "Payment below the network minimum" },
    high_fee: { tone: "warn", heading: "Check the transaction fee" },
    dropped_change: { tone: "warn", heading: "No change returned" },
    ambiguous_address: { tone: "danger", heading: "Check the recipient address" },
    account_activation: { tone: "warn", heading: "New recipient account" },
    account_deletion: { tone: "danger", heading: "Account deletion" },
    rent_exemption: { tone: "warn", heading: "Account rent requirement" },
    replacement: { tone: "warn", heading: "Transaction replacement" },
    child_pays: { tone: "warn", heading: "Speed-up transaction" },
    estimated: { tone: "warn", heading: "Estimated values" },
    repeated_payment: { tone: "warn", heading: "Same payment still pending" },
} satisfies Record<TxWarningKind, Pick<ComponentProps<typeof Callout>, "tone" | "heading">>

function isDangerous({ kind }: TxWarning): boolean {
    return WARNING_CALLOUTS[kind].tone === "danger"
}

interface ReviewStepProps {
    flow: Pick<SendController<unknown>, "state" | "reset" | "confirm">
    isReturningCoins?: boolean | undefined
}

export function ReviewStep({ flow, isReturningCoins = false }: ReviewStepProps) {
    const { state } = flow
    const [password, setPassword] = useState("")
    const [isDetailsOpen, setIsDetailsOpen] = useState(false)
    const changedId = state.status === "preview" && state.hasChanged ? state.prepared.id : null
    const [clearedForId, setClearedForId] = useState<PendingTxId | null>(null)
    if (changedId !== null && changedId !== clearedForId) {
        setClearedForId(changedId)
        setPassword("")
    }
    const payeeName = partyName(preparedOf(state)?.payee ?? null)
    let preview = preparedOf(state)?.preview ?? null
    if (state.status === "rebuilding") {
        preview = state.approved
    }
    const passwordError = state.status === "preview" ? state.passwordError : null
    const isSending = state.status !== "preview"
    const canConfirm = password !== "" && !isSending

    if (state.status === "unresolved") {
        return (
            <>
                <DialogHeader>
                    <DialogTitle>Transaction status unknown</DialogTitle>
                </DialogHeader>
                <DialogBody>
                    <Callout tone="warn" heading="No clear answer from the network">
                        {state.message}
                    </Callout>
                </DialogBody>
                <DialogFooter>
                    <DialogClose render={<Button variant="secondary" />}>Close</DialogClose>
                </DialogFooter>
            </>
        )
    }

    if (preview === null) {
        return null
    }
    const warnings = preview.warnings.toSorted(
        (a, b) => Number(isDangerous(b)) - Number(isDangerous(a)),
    )

    return (
        <DialogForm
            onSubmit={() => {
                if (canConfirm) {
                    flow.confirm(password)
                }
            }}
        >
            <DialogHeader>
                <DialogTitle>Review transaction</DialogTitle>
                <DialogDescription>Sending cannot be undone.</DialogDescription>
            </DialogHeader>

            <DialogBody>
                {warnings.map((warning, i) => (
                    <Callout
                        key={`${String(i)}:${warning.kind}`}
                        {...WARNING_CALLOUTS[warning.kind]}
                    >
                        {warning.message}
                    </Callout>
                ))}

                <Card className="flex flex-col gap-1 p-3 text-body">
                    {isReturningCoins ? (
                        <span className="text-caption text-fg-faint">Returned to you</span>
                    ) : null}
                    <p className="flex flex-wrap items-baseline gap-x-2">
                        <CryptoAmount
                            amount={preview.amount}
                            asset={preview.asset}
                            className="text-headline"
                        />
                        <FiatAmount
                            amount={preview.amount}
                            asset={preview.asset}
                            className="not-data-[stale=true]:text-fg-muted"
                        />
                    </p>
                    <ReviewRow label="Chain">
                        <ChainLogo chain={preview.chain} className="size-icon-sm" />
                        <span className="truncate">{chainName(preview.chain)}</span>
                    </ReviewRow>
                    <ReviewRow label="From">
                        <span className="flex min-w-0 flex-col">
                            <SourceLabel preview={preview} />
                            <AddressList
                                addresses={preview.from}
                                className="font-mono select-text"
                            />
                        </span>
                    </ReviewRow>
                    <ReviewRow label="To">
                        <span className="flex min-w-0 flex-col">
                            <span className="wrap-anywhere">{payeeName}</span>
                            <MonoWithCopy value={preview.to} />
                        </span>
                    </ReviewRow>
                    {chainMeta(preview.chain).hasDestinationTags ? (
                        <ReviewRow label="Destination tag">
                            <span>
                                {preview.destinationTag === null
                                    ? "None"
                                    : String(preview.destinationTag)}
                            </span>
                        </ReviewRow>
                    ) : null}
                    {preview.comment === null ? null : (
                        <ReviewRow label="Comment">
                            <bdi className="min-w-0 wrap-anywhere select-text">
                                {preview.comment}
                            </bdi>
                        </ReviewRow>
                    )}
                    <div className="flex flex-wrap items-baseline gap-x-4 gap-y-1">
                        <ReviewCost label="Fee">
                            <CryptoAmount amount={preview.fee} asset={nativeAsset(preview.chain)} />
                            <FiatAmount
                                amount={preview.fee}
                                asset={nativeAsset(preview.chain)}
                                className="text-caption text-fg-faint"
                            />
                        </ReviewCost>
                        {preview.rent === null ? null : (
                            <ReviewCost label="Token account rent">
                                <CryptoAmount
                                    amount={preview.rent}
                                    asset={nativeAsset(preview.chain)}
                                />
                                <FiatAmount
                                    amount={preview.rent}
                                    asset={nativeAsset(preview.chain)}
                                    className="text-caption text-fg-faint"
                                />
                            </ReviewCost>
                        )}
                        {isReturningCoins ? null : (
                            <ReviewCost label="Total">
                                <span className="flex flex-wrap items-baseline gap-1 font-semibold">
                                    <TotalAmount preview={preview} />
                                </span>
                                <TotalFiat preview={preview} />
                            </ReviewCost>
                        )}
                    </div>
                </Card>

                <Field label="Password" error={passwordError}>
                    <PasswordInput
                        autoFocus
                        autoComplete="current-password"
                        value={password}
                        onChange={(e) => {
                            setPassword(e.target.value)
                        }}
                    />
                </Field>
            </DialogBody>

            <DialogFooter>
                <Button
                    variant="ghost"
                    className="mr-auto"
                    onClick={() => {
                        setIsDetailsOpen(true)
                    }}
                >
                    Details
                </Button>
                {changedId === null ? null : (
                    <DialogFooterNote tone="warn">
                        The transaction changed after it expired. Review it and confirm again.
                    </DialogFooterNote>
                )}
                <Button
                    variant="secondary"
                    disabled={isSending}
                    onClick={() => {
                        flow.reset()
                    }}
                >
                    Back
                </Button>
                <Button type="submit" isLoading={isSending} disabled={!canConfirm}>
                    Sign and send
                </Button>
            </DialogFooter>

            <DetailsDialog
                open={isDetailsOpen}
                onOpenChange={setIsDetailsOpen}
                items={[
                    { label: "From", value: <SourceList sources={preview.from} /> },
                    ...preview.details,
                ]}
            />
        </DialogForm>
    )
}
