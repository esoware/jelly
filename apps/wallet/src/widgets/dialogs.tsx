import { useState } from "react"
import type { ReactNode } from "react"

import type { WalletRecord } from "@/ipc/bindings.gen.ts"
import { ipc } from "@/ipc/client.ts"
import type { IpcError } from "@/ipc/client.ts"
import { describeFailure } from "@/lib/failure.ts"
import { useIpcMutation } from "@/query/mutation.ts"
import { walletKeys, walletQueries } from "@/query/wallet.ts"
import { Callout } from "@/ui/callout.tsx"
import { FormDialog } from "@/ui/dialog.tsx"
import type { DialogStateProps } from "@/ui/dialog.tsx"
import { Field } from "@/ui/field.tsx"
import { Input } from "@/ui/input.tsx"
import { PasswordInput } from "@/ui/password-input.tsx"

interface TypedConfirmDialogProps extends DialogStateProps {
    title: string
    description: ReactNode
    confirmationText: string
    confirmLabel: string
    isPasswordRequired?: boolean | undefined
    isBusy: boolean
    errorTitle: string
    error: IpcError | null
    onConfirm: (confirmation: string, password: string) => void
}

export function TypedConfirmDialog({
    title,
    description,
    confirmationText,
    confirmLabel,
    isPasswordRequired = false,
    isBusy,
    errorTitle,
    error,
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
            failure={error === null ? null : { title: errorTitle, message: describeFailure(error) }}
            onSubmit={() => {
                onConfirm(confirmation, password)
            }}
        >
            <Callout tone="danger" heading="Permanent deletion">
                This cannot be undone.
            </Callout>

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

interface DeleteWalletDialogProps extends DialogStateProps {
    wallet: WalletRecord
    onDeleted?: (() => void) | undefined
}

export function DeleteWalletDialog({ wallet, onDeleted, ...dialog }: DeleteWalletDialogProps) {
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

    return (
        <TypedConfirmDialog
            {...dialog}
            title={`Delete ${wallet.name}`}
            description="This deletes the wallet and its keys from this device. Back up your seed phrase, passphrase, and any standalone keys first, or you may lose access to your funds."
            confirmationText={wallet.name}
            confirmLabel="Delete wallet"
            isBusy={destroy.isPending}
            errorTitle="Could not delete the wallet"
            error={destroy.error}
            onConfirm={(confirmation) => {
                destroy.mutate({ id: wallet.id, confirmation })
            }}
        />
    )
}
