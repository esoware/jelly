import { useState } from "react"
import type { ReactNode } from "react"

import type { WalletRecord } from "@/ipc/bindings.gen.ts"
import { hasCode, hasLostVault, ipc } from "@/ipc/client.ts"
import type { IpcError } from "@/ipc/client.ts"
import { describeFailure } from "@/lib/failure.ts"
import { useIpcMutation } from "@/query/mutation.ts"
import { useActiveWallet, walletKeys, walletQueries } from "@/query/wallet.ts"
import { Callout } from "@/ui/callout.tsx"
import { FormDialog } from "@/ui/dialog.tsx"
import type { DialogStateProps } from "@/ui/dialog.tsx"
import { Field } from "@/ui/field.tsx"
import { Input } from "@/ui/input.tsx"
import { PasswordInput } from "@/ui/password-input.tsx"

interface TypedConfirmDialogProps extends DialogStateProps {
    title: string
    description: ReactNode
    consequence?: ReactNode | undefined
    confirmationText: string
    confirmLabel: string
    isPasswordRequired?: boolean | undefined
    isBusy: boolean
    errorTitle: string
    errorMessage: string | null
    onConfirm: (confirmation: string, password: string) => void
}

const PERMANENT_DELETION = (
    <Callout tone="danger" heading="Permanent deletion">
        This cannot be undone.
    </Callout>
)

export function TypedConfirmDialog({
    title,
    description,
    consequence = PERMANENT_DELETION,
    confirmationText,
    confirmLabel,
    isPasswordRequired = false,
    isBusy,
    errorTitle,
    errorMessage,
    onConfirm,
    ...dialog
}: TypedConfirmDialogProps) {
    const [confirmation, setConfirmation] = useState("")
    const [password, setPassword] = useState("")
    const isReady = confirmation === confirmationText && (!isPasswordRequired || password !== "")

    return (
        <FormDialog
            {...dialog}
            title={title}
            description={description}
            size="sm"
            submitLabel={confirmLabel}
            isSubmitDisabled={!isReady}
            isDestructive
            isBusy={isBusy}
            failure={errorMessage === null ? null : { title: errorTitle, message: errorMessage }}
            onSubmit={() => {
                onConfirm(confirmation, password)
            }}
        >
            {consequence}

            <Field
                label="Confirmation"
                hint={
                    <>
                        Type{" "}
                        <span className="font-mono font-semibold break-all whitespace-pre-wrap text-fg">
                            {confirmationText}
                        </span>{" "}
                        to confirm.
                    </>
                }
            >
                <Input
                    autoFocus
                    autoComplete="off"
                    isMono
                    value={confirmation}
                    onChange={(e) => {
                        setConfirmation(e.target.value)
                    }}
                />
            </Field>

            {isPasswordRequired ? (
                <Field label="Password">
                    <PasswordInput
                        autoComplete="current-password"
                        value={password}
                        onChange={(e) => {
                            setPassword(e.target.value)
                        }}
                    />
                </Field>
            ) : null}
        </FormDialog>
    )
}

interface DeleteWallet {
    id: number
    confirmation: string
}

function forgetFailure(error: IpcError): string {
    return hasCode(error, "unsupported")
        ? "The key file is there again, so nothing was removed. Close this and unlock the wallet."
        : describeFailure(error)
}

interface ForgetWalletDialogProps extends DialogStateProps {
    wallet: WalletRecord
    isFileDamaged: boolean
    onForgotten?: (() => void) | undefined
}

export function ForgetWalletDialog({
    wallet,
    isFileDamaged,
    onForgotten,
    ...dialog
}: ForgetWalletDialogProps) {
    const forget = useIpcMutation<null, DeleteWallet>({
        mutationFn: (variables) => ipc.forgetWallet(variables.id, variables.confirmation),
        invalidates: [walletKeys.root, walletQueries.lockState().queryKey],
        shouldRefreshOnError: true,
        successToast: "Wallet removed from the list",
        errorTitle: null,
        onDone: () => {
            dialog.onOpenChange(false)
            onForgotten?.()
        },
    })

    return (
        <TypedConfirmDialog
            {...dialog}
            title={`Remove ${wallet.name} from the list`}
            description={
                isFileDamaged
                    ? "The file with this wallet's keys is damaged. This removes only the wallet's entry in Jelly, with its addresses, labels, contacts, and activity."
                    : "The file with this wallet's keys is missing. This removes only the wallet's entry in Jelly, with its addresses, labels, contacts, and activity."
            }
            consequence={
                <Callout tone="warn" heading="No key and no file is deleted">
                    {`${isFileDamaged ? "The damaged file stays where it is. " : ""}If a whole key file is back in Jelly's folder, the wallet is listed again after a restart, as a recovered wallet. Its labels and contacts do not come back.`}
                </Callout>
            }
            confirmationText={wallet.name}
            confirmLabel="Remove from the list"
            isBusy={forget.isPending}
            errorTitle="Could not remove the wallet from the list"
            errorMessage={forget.error === null ? null : forgetFailure(forget.error)}
            onConfirm={(confirmation) => {
                forget.mutate({ id: wallet.id, confirmation })
            }}
        />
    )
}

interface DeleteWalletDialogProps extends DialogStateProps {
    wallet: WalletRecord
    onDeleted?: (() => void) | undefined
}

const OPEN_WALLET_ADVICE =
    "The wallet is still open, so its keys are not lost yet. Export its seed phrase and standalone keys now. Changing the password writes the file again."

function deleteFailure(error: IpcError): string {
    const failure = describeFailure(error)
    return hasLostVault(error) ? `${failure} ${OPEN_WALLET_ADVICE}` : failure
}

function deletionConsequence({ isBackedUp, standaloneKeyCount }: WalletRecord): string {
    const sentences = ["This cannot be undone."]
    if (!isBackedUp) {
        sentences.push("You have not confirmed that you backed up its seed phrase.")
    }
    if (standaloneKeyCount === 1) {
        sentences.push(
            "The seed phrase does not restore its standalone key. Export that key first.",
        )
    } else if (standaloneKeyCount > 1) {
        sentences.push(
            `The seed phrase does not restore its ${String(standaloneKeyCount)} standalone keys. Export those keys first.`,
        )
    }
    return sentences.join(" ")
}

export function DeleteWalletDialog({ wallet, onDeleted, ...dialog }: DeleteWalletDialogProps) {
    const { walletId } = useActiveWallet()
    const isOpenWallet = walletId === wallet.id
    const destroy = useIpcMutation<null, DeleteWallet>({
        mutationFn: (variables) => ipc.deleteWallet(variables.id, variables.confirmation),
        invalidates: [walletKeys.root, walletQueries.lockState().queryKey],
        shouldRefreshOnError: true,
        successToast: "Wallet deleted",
        errorTitle: null,
        onDone: () => {
            dialog.onOpenChange(false)
            onDeleted?.()
        },
    })

    if (hasLostVault(destroy.error) && !isOpenWallet) {
        return (
            <ForgetWalletDialog
                {...dialog}
                wallet={wallet}
                isFileDamaged={hasCode(destroy.error, "vault_unreadable")}
                onForgotten={onDeleted}
            />
        )
    }

    return (
        <TypedConfirmDialog
            {...dialog}
            title={`Delete ${wallet.name}`}
            description="This deletes the wallet and its keys from this device. Back up your seed phrase, passphrase, any standalone keys, and a Monero seed you brought in first, or you may lose access to your funds."
            consequence={
                <Callout tone="danger" heading="Permanent deletion">
                    {deletionConsequence(wallet)}
                </Callout>
            }
            confirmationText={wallet.name}
            confirmLabel="Delete wallet"
            isBusy={destroy.isPending}
            errorTitle="Could not delete the wallet"
            errorMessage={destroy.error === null ? null : deleteFailure(destroy.error)}
            onConfirm={(confirmation) => {
                destroy.mutate({ id: wallet.id, confirmation })
            }}
        />
    )
}
