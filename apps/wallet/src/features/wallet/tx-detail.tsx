import { keepPreviousData, useQuery } from "@tanstack/react-query"
import { useState } from "react"
import type { ReactNode } from "react"

import { NORMAL_FEE } from "@/features/wallet/fee-form.ts"
import { FeeSection, useFeeQuote } from "@/features/wallet/fee.tsx"
import { ReviewStep } from "@/features/wallet/send-review.tsx"
import { useSend } from "@/features/wallet/send-state.ts"
import { TxFacts } from "@/features/wallet/tx-facts.tsx"
import { TxAmount } from "@/features/wallet/tx-parts.tsx"
import type {
    ChainId,
    FeeSelection,
    PendingChange,
    PreparedTx,
    TxEntry,
    TxId,
} from "@/ipc/bindings.gen.ts"
import { ipc } from "@/ipc/client.ts"
import { assetChain, assetSymbol, chainMeta, nativeAsset } from "@/lib/chain.ts"
import { LOOKALIKE_LABEL, canBumpFee, canCancel, txTitle } from "@/lib/tx.ts"
import { addressQueries } from "@/query/address.ts"
import { txPageQuery, txQueries } from "@/query/tx.ts"
import type { QuoteTarget } from "@/query/tx.ts"
import { Button } from "@/ui/button.tsx"
import { Callout } from "@/ui/callout.tsx"
import {
    Dialog,
    DialogBody,
    DialogDescription,
    DialogFooter,
    DialogFooterNote,
    DialogForm,
    DialogHeader,
    DialogPopup,
    DialogTitle,
    DialogTransition,
} from "@/ui/dialog.tsx"
import type { DialogStateProps } from "@/ui/dialog.tsx"
import { CryptoAmount } from "@/widgets/amounts.tsx"
import { DetailList } from "@/widgets/copyable.tsx"

interface ReplacementCopy {
    title: string
    description: string
    amountLabel: string
}

const SPEED_UP_COPY: ReplacementCopy = {
    title: "Bump fee",
    description:
        "Pay a higher fee so this transaction confirms sooner. The review shows how the fee is paid before you sign.",
    amountLabel: "Amount",
}

const CANCEL_COPY: ReplacementCopy = {
    title: "Cancel transaction",
    description:
        "Send nothing to yourself in this transaction's place, so it never confirms. If it confirms first, the cancel never runs and costs nothing.",
    amountLabel: "Amount not sent",
}

const COIN_CANCEL_COPY: ReplacementCopy = {
    ...CANCEL_COPY,
    description:
        "Return this payment's coins to your wallet before it confirms. If the payment confirms first, the cancel never runs and costs nothing.",
}

function replacementCopy(replacement: PendingChange, chain: ChainId): ReplacementCopy {
    if (replacement === "speed_up") {
        return SPEED_UP_COPY
    }
    return chainMeta(chain).canPoolSources ? COIN_CANCEL_COPY : CANCEL_COPY
}

interface ReplacementStepProps {
    replacement: PendingChange
    row: TxEntry
    isBusy: boolean
    error: string | null
    onBack: () => void
    onSubmit: () => void
    children: ReactNode
}

function ReplacementStep({
    replacement,
    row,
    isBusy,
    error,
    onBack,
    onSubmit,
    children,
}: ReplacementStepProps) {
    const copy = replacementCopy(replacement, assetChain(row.asset))
    return (
        <DialogForm
            onSubmit={() => {
                if (!isBusy) {
                    onSubmit()
                }
            }}
        >
            <DialogHeader>
                <DialogTitle>{copy.title}</DialogTitle>
                <DialogDescription>{copy.description}</DialogDescription>
            </DialogHeader>

            <DialogBody>
                <DetailList
                    items={[
                        {
                            label: "Current fee",
                            value: (
                                <CryptoAmount
                                    amount={row.fee}
                                    asset={nativeAsset(assetChain(row.asset))}
                                    hasFiat
                                />
                            ),
                        },
                        {
                            label: copy.amountLabel,
                            value: <CryptoAmount amount={row.amount} asset={row.asset} hasFiat />,
                        },
                    ]}
                />
                {children}
            </DialogBody>

            <DialogFooter>
                {error === null ? null : <DialogFooterNote tone="danger">{error}</DialogFooterNote>}
                <Button variant="secondary" onClick={onBack}>
                    Back
                </Button>
                <Button type="submit" isLoading={isBusy}>
                    Review
                </Button>
            </DialogFooter>
        </DialogForm>
    )
}

const STEPS = ["details", "fee", "review"] as const

type Step = (typeof STEPS)[number]

interface ReplacementIntent {
    replacement: PendingChange
    txid: TxId
    fee: FeeSelection
}

function prepareReplacement(intent: ReplacementIntent): Promise<PreparedTx> {
    return ipc.prepareChange(intent.txid, intent.replacement, intent.fee)
}

interface TxDetailContentProps {
    opened: TxEntry
    addressId: number | null
    shouldNameNative: boolean
    onClose: () => void
}

function TxDetailContent({ opened, addressId, shouldNameNative, onClose }: TxDetailContentProps) {
    const { asset } = opened
    const chain = assetChain(asset)
    const [originalTxid, setOriginalTxid] = useState<string | null>(null)
    const isSuperseded = originalTxid !== null
    const current = useQuery({
        ...txQueries.page(
            txPageQuery({
                chain,
                asset: isSuperseded ? null : asset,
                addressId,
                txid: originalTxid ?? opened.txid,
            }),
        ),
        staleTime: 0,
        placeholderData: keepPreviousData,
    })
    const row = current.data?.rows.at(0) ?? opened
    const ownRows = useQuery(addressQueries.list(chain)).data ?? []
    const isCancellable =
        !isSuperseded &&
        canCancel(
            row,
            ownRows.map((entry) => entry.address),
        )
    const [chosenReplacement, setChosenReplacement] = useState<PendingChange | null>(null)

    const [fee, setFee] = useState<FeeSelection>(NORMAL_FEE)
    const txid: TxId = { chain, value: row.txid }

    const flow = useSend<ReplacementIntent>({
        prepare: prepareReplacement,
        prepareErrorTitle:
            chosenReplacement === "cancel"
                ? "Could not build the cancel"
                : "Could not build the replacement",
        onSubmitted: onClose,
    })

    const isOffered = chosenReplacement === "cancel" ? isCancellable : canBumpFee(row)
    const replacement = isOffered || flow.isBusy ? chosenReplacement : null
    const quoteTarget: QuoteTarget = { kind: "change", txid, change: replacement ?? "speed_up" }
    const feeQuote = useFeeQuote(quoteTarget, replacement === null ? null : fee)

    function begin(next: PendingChange): void {
        setFee(NORMAL_FEE)
        setChosenReplacement(next)
    }

    let step: Step = "details"
    let content: ReactNode = (
        <>
            <DialogHeader>
                <DialogTitle>{txTitle(row, assetSymbol(row.asset), shouldNameNative)}</DialogTitle>
                <DialogDescription>
                    <TxAmount row={row} />
                </DialogDescription>
            </DialogHeader>
            <DialogBody hasFooter={false}>
                {row.lookalikeOf === null ? null : (
                    <Callout tone="danger" heading={LOOKALIKE_LABEL}>
                        {`The sender is another address than ${row.lookalikeOf}, but both start and end alike. Scammers send such payments so that you copy the wrong address later. Do not send anything to it.`}
                    </Callout>
                )}
                <TxFacts
                    row={row}
                    ownRows={ownRows}
                    isSuperseded={isSuperseded}
                    isCancellable={isCancellable}
                    onBumpFee={() => {
                        begin("speed_up")
                    }}
                    onCancel={() => {
                        begin("cancel")
                    }}
                    onShowOther={() => {
                        setOriginalTxid(isSuperseded ? null : row.replacedTxid)
                    }}
                />
            </DialogBody>
        </>
    )
    if (flow.isReviewing) {
        step = "review"
        content = (
            <ReviewStep
                flow={flow}
                isReturningCoins={chosenReplacement === "cancel" && chainMeta(chain).canPoolSources}
            />
        )
    } else if (replacement !== null) {
        step = "fee"
        content = (
            <ReplacementStep
                replacement={replacement}
                row={row}
                isBusy={flow.isBusy}
                error={flow.error}
                onBack={() => {
                    flow.reset()
                    setChosenReplacement(null)
                }}
                onSubmit={() => {
                    flow.start({ replacement, txid, fee })
                }}
            >
                <FeeSection
                    chain={chain}
                    target={quoteTarget}
                    fee={fee}
                    quote={feeQuote}
                    onFeeChange={setFee}
                />
            </ReplacementStep>
        )
    }

    return (
        <DialogTransition step={STEPS.indexOf(step)} isLocked={flow.isSubmitting}>
            {content}
        </DialogTransition>
    )
}

interface TxDetailDialogProps extends DialogStateProps {
    row: TxEntry | null
    addressId: number | null
    shouldNameNative: boolean
}

export function TxDetailDialog({
    open,
    onOpenChange,
    onOpenChangeComplete,
    row,
    addressId,
    shouldNameNative,
}: TxDetailDialogProps) {
    if (row === null) {
        return null
    }
    return (
        <Dialog open={open} onOpenChange={onOpenChange} onOpenChangeComplete={onOpenChangeComplete}>
            <DialogPopup>
                <TxDetailContent
                    opened={row}
                    addressId={addressId}
                    shouldNameNative={shouldNameNative}
                    onClose={() => {
                        onOpenChange(false)
                    }}
                />
            </DialogPopup>
        </Dialog>
    )
}
