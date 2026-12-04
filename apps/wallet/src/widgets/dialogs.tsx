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
    error: IpcError | null
    onConfirm: (confirmation: string, password: string) => void
}

export function TypedConfirmDialog({
    open,
    onOpenChange,
    onOpenChangeComplete,
    title,
    description,
    confirmationText,
    confirmLabel,
    isPasswordRequired = false,
    isBusy,
    error,
    onConfirm,
}: TypedConfirmDialogProps) {
    const [confirmation, setConfirmation] = useState("")
    const [password, setPassword] = useState("")
    const isReady = confirmation === confirmationText && (!isPasswordRequired || password !== "")

    return (
        <FormDialog
            open={open}
            onOpenChange={onOpenChange}
            onOpenChangeComplete={onOpenChangeComplete}
            title={title}
            description={description}
            size="sm"
            submitLabel={confirmLabel}
            isSubmitDisabled={!isReady}
            isDestructive
            isBusy={isBusy}
            error={error === null ? null : describeFailure(error)}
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
                        <span className="font-mono font-semibold break-all text-fg">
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
    onDeleted: (walletId: number) => void
}

export function DeleteWalletDialog({
    open,
    onOpenChange,
    onOpenChangeComplete,
    wallet,
    onDeleted,
}: DeleteWalletDialogProps) {
    const destroy = useIpcMutation<null, DeleteWallet>({
        mutationFn: (variables) => ipc.deleteWallet(variables.id, variables.confirmation),
        invalidates: [walletKeys.root, walletQueries.lockState().queryKey],
        shouldRefreshOnError: true,
        successToast: "Wallet deleted",
        errorTitle: "Could not delete the wallet",
        onDone: (_data, variables) => {
            onOpenChange(false)
            onDeleted(variables.id)
        },
    })

    return (
        <TypedConfirmDialog
            open={open}
            onOpenChange={onOpenChange}
            onOpenChangeComplete={onOpenChangeComplete}
            title={`Delete ${wallet.name}`}
            description="This deletes the wallet and its keys from this device. Back up your seed phrase, passphrase, and any standalone keys first, or you may lose access to your funds."
            confirmationText={wallet.name}
            confirmLabel="Delete wallet"
            isBusy={destroy.isPending}
            error={destroy.error}
            onConfirm={(confirmation) => {
                destroy.mutate({ id: wallet.id, confirmation })
            }}
        />
    )
}
