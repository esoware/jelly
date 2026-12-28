import { useQuery, useSuspenseQuery } from "@tanstack/react-query"
import { useDeferredValue, useState } from "react"

import { CreateAddressButton } from "@/features/wallet/address-dialogs.tsx"
import { NORMAL_FEE, withEstimatedGas } from "@/features/wallet/fee-form.ts"
import {
    FeeSection,
    QUOTE_DELAY_MS,
    isUnderfunded,
    quoteOf,
    useFeeQuote,
} from "@/features/wallet/fee.tsx"
import { hasLinkParts, linkedAsset } from "@/features/wallet/payment-link.ts"
import type { PaymentLink } from "@/features/wallet/payment-link.ts"
import {
    AccountDeletionField,
    AdvancedFields,
    AmountField,
    CommentField,
    DestinationTagField,
    RecipientField,
    SourceFields,
} from "@/features/wallet/send-fields.tsx"
import { ReviewStep } from "@/features/wallet/send-review.tsx"
import {
    buildTxRequest,
    displayableInput,
    emptyAmount,
    parseAmountInput,
    useSend,
    withEntry,
} from "@/features/wallet/send-state.ts"
import type { AmountInput, SendFormErrors } from "@/features/wallet/send-state.ts"
import type {
    AddressRecord,
    AmountEntry,
    AssetId,
    ChainId,
    FeeSelection,
    PaymentRequest,
    TxRequest,
} from "@/ipc/bindings.gen.ts"
import { ipc } from "@/ipc/client.ts"
import { ZERO_AMOUNT, addAmounts, formatAmount } from "@/lib/amount.ts"
import { accountMembers, assetDecimals, assetLabel, chainMeta, isSameAsset } from "@/lib/chain.ts"
import { describeFailure } from "@/lib/failure.ts"
import { trimmedOrNull } from "@/lib/format.ts"
import { addressBalance, canSpendAsset, spendableAmount } from "@/lib/portfolio.ts"
import { addressQueries } from "@/query/address.ts"
import { moneyQueries } from "@/query/money.ts"
import { settingQueries, useSettingMutation } from "@/query/setting.ts"
import { tokenQueries } from "@/query/token.ts"
import type { QuoteTarget } from "@/query/tx.ts"
import { useFiatCurrency, usePrice } from "@/store.ts"
import { Button } from "@/ui/button.tsx"
import {
    Dialog,
    DialogBody,
    DialogFooter,
    DialogFooterNote,
    DialogForm,
    DialogHeader,
    DialogPopup,
    DialogTitle,
    DialogTransition,
} from "@/ui/dialog.tsx"
import { useSettled } from "@/ui/use-settled.ts"
import { ListStatus } from "@/widgets/list-status.tsx"

function useQuotedText(text: string): string {
    const settled = useSettled(text, QUOTE_DELAY_MS)
    return text === "" ? text : settled
}

function useQuotedInput(input: AmountInput): AmountInput {
    const settled = useSettled(input, QUOTE_DELAY_MS)
    return input.kind === "max" || input.text === "" ? input : settled
}

interface SendContentProps {
    chain: ChainId
    defaultAsset: AssetId
    onSent: () => void
}

function SendContent({ chain, defaultAsset, onSent }: SendContentProps) {
    const addresses = useQuery(addressQueries.list(chain))
    const balances = useQuery(moneyQueries.balances())
    const settings = useSuspenseQuery(settingQueries.all())

    const tokens = useSuspenseQuery(tokenQueries.all()).data

    const [link, setLink] = useState<PaymentLink | null>(null)
    const canChooseEntry = settings.data.isPriceFeedEnabled
    const savedEntry: AmountEntry = canChooseEntry ? settings.data.amountEntry : "units"
    const entry: AmountEntry = link?.isInUnits === true ? "units" : savedEntry

    const [chosenFromIds, setChosenFromIds] = useState<readonly number[] | null>(null)
    const [chosenAsset, setChosenAsset] = useState<AssetId | null>(null)
    const [to, setTo] = useState("")
    const [destinationTag, setDestinationTag] = useState("")
    const [comment, setComment] = useState("")
    const [amountInput, setAmountInput] = useState<AmountInput>(() => emptyAmount(entry))
    const [shouldDeleteAccount, setShouldDeleteAccount] = useState(false)
    const [nonce, setNonce] = useState("")
    const [data, setData] = useState("")
    const [fee, setFee] = useState<FeeSelection>(NORMAL_FEE)
    const [shouldShowErrors, setShouldShowErrors] = useState(false)

    const saveEntry = useSettingMutation<AmountEntry>({
        mutationFn: ipc.setAmountEntry,
        patch: (amountEntry) => ({ amountEntry }),
        errorTitle: "Could not change how amounts are entered",
    })

    const asset = chosenAsset ?? defaultAsset
    const price = usePrice(asset)
    const currency = useFiatCurrency()

    const sourceAddresses = addresses.data ?? []
    const balanceRows = balances.data ?? []

    function sourceIdsFor(wanted: AssetId): number[] {
        const holder =
            sourceAddresses.find((row) => canSpendAsset(balanceRows, row.id, wanted)) ??
            sourceAddresses.at(0)
        return holder === undefined ? [] : [holder.id]
    }

    if (chosenFromIds === null && sourceAddresses.length > 0 && !balances.isPending) {
        setChosenFromIds(sourceIdsFor(asset))
    }
    const fromIds = chosenFromIds ?? sourceIdsFor(asset)
    const sources = fromIds.flatMap((id) => sourceAddresses.filter((row) => row.id === id))
    const payers = sources.flatMap((row) => accountMembers(sourceAddresses, row))

    function balanceFor(addressId: number, wanted: AssetId): bigint | null {
        const balance = addressBalance(balanceRows, addressId, wanted)
        return balance === undefined ? null : spendableAmount(balance)
    }

    function totalOf(rows: readonly AddressRecord[], wanted: AssetId): bigint | null {
        let total: bigint | null = ZERO_AMOUNT
        for (const row of rows) {
            total = addAmounts(total, balanceFor(row.id, wanted))
        }
        return total
    }

    function totalFor(wanted: AssetId): bigint | null {
        return totalOf(sources, wanted)
    }

    const displayedInput = displayableInput(amountInput, entry, price)
    const parsedAmount = parseAmountInput(displayedInput, asset, currency, price)

    const quotedInput = useQuotedInput(amountInput)
    const quotedTag = useQuotedText(destinationTag)
    const quotedComment = useQuotedText(comment)
    const quotedNonce = useQuotedText(nonce)
    const quotedData = useQuotedText(data)
    const isQuoteSettled =
        quotedInput === amountInput &&
        quotedTag === destinationTag &&
        quotedComment === comment &&
        quotedNonce === nonce &&
        quotedData === data

    const trimmedTo = to.trim()
    const deferredTo = useDeferredValue(trimmedTo)
    const validation = useQuery(addressQueries.validate(chain, deferredTo))
    const request = validation.data ?? null
    const isRecipientChecked = request !== null && deferredTo === trimmedTo
    const isReadingRecipient =
        trimmedTo !== "" && (deferredTo !== trimmedTo || validation.isFetching)

    function pickSources(wanted: AssetId): readonly number[] | null {
        return fromIds.some((id) => canSpendAsset(balanceRows, id, wanted))
            ? chosenFromIds
            : sourceIdsFor(wanted)
    }

    function changeAsset(next: AssetId, nextFromIds: readonly number[] | null): void {
        setChosenAsset(next)
        if (nextFromIds !== chosenFromIds) {
            setChosenFromIds(nextFromIds)
            setNonce("")
        }
        setAmountInput(emptyAmount(savedEntry))
        setData("")
        setFee(withEstimatedGas(fee))
    }

    function leaveLink(): void {
        if (link === null) {
            return
        }
        setLink(null)
        if (link.earlierChoice !== null) {
            const { asset: earlierAsset, fromIds: earlierFromIds } = link.earlierChoice
            changeAsset(
                earlierAsset,
                chosenFromIds === link.fromIds ? earlierFromIds : chosenFromIds,
            )
        } else if (link.amountInput !== null && link.amountInput === amountInput) {
            setAmountInput(emptyAmount(savedEntry))
        }
    }

    function changeRecipient(next: string, nextTag: string, nextComment: string): void {
        leaveLink()
        setTo(next)
        setDestinationTag(nextTag)
        setComment(nextComment)
        setFee(withEstimatedGas(fee))
    }

    function followLink(linked: PaymentRequest, wanted: AssetId): void {
        const isSwitching = !isSameAsset(wanted, asset)
        const nextFromIds = isSwitching ? pickSources(wanted) : chosenFromIds
        if (isSwitching) {
            changeAsset(wanted, nextFromIds)
        }
        const isAmountFree =
            !shouldDeleteAccount &&
            (isSwitching || (amountInput.kind === "typed" && amountInput.text === ""))
        const filledInput: AmountInput | null =
            linked.amount !== null && isAmountFree
                ? {
                      kind: "typed",
                      entry: "units",
                      text: formatAmount(linked.amount, assetDecimals(wanted), {
                          shouldGroup: false,
                      }),
                  }
                : null
        if (filledInput !== null) {
            setAmountInput(filledInput)
        }
        setTo(linked.address)
        if (linked.destinationTag !== null) {
            setDestinationTag(String(linked.destinationTag))
        }
        if (linked.comment !== null) {
            setComment(linked.comment)
        }
        setLink({
            earlierChoice: isSwitching ? { asset, fromIds: chosenFromIds } : null,
            fromIds: nextFromIds,
            amount: linked.amount,
            amountInput: filledInput,
            isInUnits: filledInput !== null,
            expiresAtUnixSecs: linked.expiresAtUnixSecs,
        })
    }

    const isRecipientSettled = useSettled(trimmedTo, QUOTE_DELAY_MS) === trimmedTo
    const openLink =
        isRecipientChecked && request.address !== trimmedTo && hasLinkParts(request)
            ? request
            : null
    const wantedAsset = openLink === null ? null : linkedAsset(openLink, chain, tokens)
    if (openLink !== null && wantedAsset?.isOk === true && isRecipientSettled) {
        followLink(openLink, wantedAsset.value ?? asset)
    }
    const linkError = wantedAsset?.isOk === false ? wantedAsset.error : null
    const recipientError = validation.isError ? describeFailure(validation.error) : linkError
    const canonicalTo = openLink === null ? (request?.address ?? null) : null
    const payee =
        canonicalTo !== null && isRecipientChecked
            ? { address: canonicalTo, reference: trimmedOrNull(`${destinationTag}${comment}`) }
            : null
    const expiresAtUnixSecs = link?.expiresAtUnixSecs ?? null

    const quoteBuilt =
        canonicalTo === null
            ? null
            : buildTxRequest(
                  {
                      sources,
                      asset,
                      to: deferredTo,
                      amount: parseAmountInput(
                          displayableInput(quotedInput, entry, price),
                          asset,
                          currency,
                          price,
                      ),
                      shouldDeleteAccount,
                      destinationTag: quotedTag,
                      comment: quotedComment,
                      expiresAtUnixSecs,
                      nonce: quotedNonce,
                      data: quotedData,
                  },
                  NORMAL_FEE,
              )
    const quoteTarget: QuoteTarget = {
        kind: "send",
        request: quoteBuilt?.isOk === true ? quoteBuilt.request : null,
    }
    const settledQuote = useFeeQuote(quoteTarget, fee)
    const feeQuote = isQuoteSettled
        ? settledQuote
        : { ...settledQuote, isCurrent: false, isFetching: canonicalTo !== null }
    const sendBuilt = buildTxRequest(
        {
            sources,
            asset,
            to: trimmedTo,
            amount: parsedAmount,
            shouldDeleteAccount,
            destinationTag,
            comment,
            expiresAtUnixSecs,
            nonce,
            data,
        },
        fee,
    )
    const formErrors: SendFormErrors = shouldShowErrors && !sendBuilt.isOk ? sendBuilt.errors : {}

    const flow = useSend<TxRequest>({
        prepare: ipc.prepareTx,
        prepareErrorTitle: "Could not build the transaction",
        onSubmitted: onSent,
    })

    const isReady = addresses.isSuccess && sourceAddresses.length > 0 && openLink === null

    return (
        <DialogTransition step={flow.isReviewing ? 1 : 0} isLocked={flow.isSubmitting}>
            {flow.isReviewing ? (
                <ReviewStep flow={flow} />
            ) : (
                <DialogForm
                    onSubmit={() => {
                        if (isReady && !isReadingRecipient && !flow.isBusy) {
                            setShouldShowErrors(!sendBuilt.isOk)
                            if (sendBuilt.isOk) {
                                flow.start(sendBuilt.request)
                            }
                        }
                    }}
                >
                    <DialogHeader>
                        <DialogTitle>{`Send ${assetLabel(asset)}`}</DialogTitle>
                    </DialogHeader>
                    <DialogBody>
                        <ListStatus
                            state={addresses}
                            isEmpty={sourceAddresses.length === 0}
                            isCompact
                            errorTitle="Could not load your addresses"
                            emptyTitle="No address to send from"
                            emptyDescription="Create an address and receive to it first."
                            emptyAction={<CreateAddressButton chain={chain} />}
                            skeletonRowCount={3}
                            skeletonClassName="h-control-md"
                        >
                            <SourceFields
                                chain={chain}
                                addresses={sourceAddresses}
                                sources={sources}
                                fromError={formErrors.from}
                                onSourcesChange={(next) => {
                                    setChosenFromIds(next)
                                    setNonce("")
                                    setFee(withEstimatedGas(fee))
                                }}
                                asset={asset}
                                onAssetChange={(next) => {
                                    changeAsset(next, pickSources(next))
                                    if (link !== null) {
                                        setLink({
                                            ...link,
                                            earlierChoice: null,
                                            amount: null,
                                            amountInput: null,
                                            isInUnits: false,
                                        })
                                    }
                                }}
                                balanceFor={balanceFor}
                                totalFor={totalFor}
                            />

                            <RecipientField
                                chain={chain}
                                value={to}
                                payee={payee}
                                ownAddresses={
                                    sources.length === 1
                                        ? sourceAddresses.filter((row) => !fromIds.includes(row.id))
                                        : sourceAddresses
                                }
                                onValueChange={(next) => {
                                    changeRecipient(next, "", "")
                                }}
                                onPayeePick={({ address, reference }) => {
                                    const { hasDestinationTags, hasComments } = chainMeta(chain)
                                    changeRecipient(
                                        address,
                                        hasDestinationTags ? (reference ?? "") : "",
                                        hasComments ? (reference ?? "") : "",
                                    )
                                }}
                                error={recipientError ?? formErrors.to}
                            />

                            <DestinationTagField
                                chain={chain}
                                value={destinationTag}
                                error={formErrors.destinationTag}
                                onValueChange={setDestinationTag}
                            />

                            <AccountDeletionField
                                chain={chain}
                                shouldDelete={shouldDeleteAccount}
                                onShouldDeleteChange={(shouldDelete) => {
                                    setShouldDeleteAccount(shouldDelete)
                                    setAmountInput(
                                        shouldDelete ? { kind: "max" } : emptyAmount(entry),
                                    )
                                }}
                            />

                            <CommentField
                                chain={chain}
                                value={comment}
                                onValueChange={setComment}
                            />

                            <AmountField
                                asset={asset}
                                entry={entry}
                                canChooseEntry={canChooseEntry}
                                onEntryChange={(next) => {
                                    setAmountInput(
                                        withEntry(displayedInput, parsedAmount, asset, next),
                                    )
                                    if (link !== null) {
                                        setLink({ ...link, isInUnits: false })
                                    }
                                    saveEntry.mutate(next)
                                }}
                                input={displayedInput}
                                parsedAmount={parsedAmount}
                                onAmountChange={(text) => {
                                    setAmountInput({ kind: "typed", entry, text })
                                }}
                                maxAmount={
                                    feeQuote.isCurrent
                                        ? (quoteOf(feeQuote)?.maxAmount ?? null)
                                        : null
                                }
                                onSendMax={() => {
                                    setAmountInput({ kind: "max" })
                                }}
                                isLocked={shouldDeleteAccount}
                                balance={totalFor(asset)}
                                accountBalance={totalOf(payers, asset)}
                                isPartHeld={payers.some((row) => {
                                    const balance = addressBalance(balanceRows, row.id, asset)
                                    return balance !== undefined && balance.held.length > 0
                                })}
                                isFeeUncovered={asset.kind === "native" && isUnderfunded(feeQuote)}
                                linkAmount={link?.amount ?? null}
                                error={formErrors.amount}
                            />

                            <AdvancedFields
                                asset={asset}
                                nonce={nonce}
                                data={data}
                                nonceError={formErrors.nonce}
                                dataError={formErrors.data}
                                onNonceChange={setNonce}
                                onDataChange={(next) => {
                                    setData(next)
                                    setFee(withEstimatedGas(fee))
                                }}
                            />

                            <FeeSection
                                chain={chain}
                                target={quoteTarget}
                                fee={fee}
                                quote={feeQuote}
                                onFeeChange={setFee}
                            />
                        </ListStatus>
                    </DialogBody>
                    <DialogFooter>
                        {flow.error === null ? null : (
                            <DialogFooterNote tone="danger">{flow.error}</DialogFooterNote>
                        )}
                        <Button type="submit" isLoading={flow.isBusy} disabled={!isReady}>
                            Review
                        </Button>
                    </DialogFooter>
                </DialogForm>
            )}
        </DialogTransition>
    )
}

interface SendDialogProps {
    chain: ChainId
    asset: AssetId
    open: boolean
    onOpenChange: (open: boolean) => void
}

export function SendDialog({ chain, asset, open, onOpenChange }: SendDialogProps) {
    return (
        <Dialog open={open} onOpenChange={onOpenChange} canCloseOnOutsideClick={false}>
            <DialogPopup>
                <SendContent
                    chain={chain}
                    defaultAsset={asset}
                    onSent={() => {
                        onOpenChange(false)
                    }}
                />
            </DialogPopup>
        </Dialog>
    )
}
