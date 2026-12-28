import { useState } from "react"

import type { AddressRecord } from "@/ipc/bindings.gen.ts"
import { hasCode, ipc } from "@/ipc/client.ts"
import { describeFailure } from "@/lib/failure.ts"
import { useIpcMutation } from "@/query/mutation.ts"
import { Button } from "@/ui/button.tsx"
import { Callout } from "@/ui/callout.tsx"
import {
    Dialog,
    DialogBody,
    DialogClose,
    DialogDescription,
    DialogFooter,
    DialogForm,
    DialogHeader,
    DialogPopup,
    DialogTitle,
    DialogTransition,
} from "@/ui/dialog.tsx"
import type { DialogStateProps } from "@/ui/dialog.tsx"
import { Field } from "@/ui/field.tsx"
import { PasswordInput } from "@/ui/password-input.tsx"
import { Textarea } from "@/ui/textarea.tsx"
import { MonoWithCopy } from "@/widgets/copyable.tsx"

const MESSAGE_ROWS = 4

interface SignMessage {
    text: string
    password: string
}

interface SignedMessage {
    text: string
    signature: string
}

interface SignMessageDialogProps extends DialogStateProps {
    row: AddressRecord
}

export function SignMessageDialog({ row, ...dialog }: SignMessageDialogProps) {
    const [text, setText] = useState("")
    const [password, setPassword] = useState("")

    const sign = useIpcMutation<SignedMessage, SignMessage>({
        mutationFn: async (variables) => ({
            text: variables.text,
            signature: await ipc.signMessage(row.id, variables.text, variables.password),
        }),
        errorTitle: null,
        onDone: () => {
            setPassword("")
        },
    })
    const signed = sign.data ?? null
    const isPasswordWrong = hasCode(sign.error, "wrong_password")
    const failure = sign.error === null ? null : describeFailure(sign.error)

    return (
        <Dialog {...dialog} isLocked={sign.isPending}>
            <DialogPopup>
                <DialogHeader>
                    <DialogTitle>Sign message</DialogTitle>
                    <DialogDescription>
                        A signature proves that you control this address. It moves no funds.
                    </DialogDescription>
                </DialogHeader>

                <DialogTransition step={signed === null ? 0 : 1}>
                    {signed === null ? (
                        <DialogForm
                            onSubmit={() => {
                                if (!sign.isPending && text !== "" && password !== "") {
                                    sign.mutate({ text, password })
                                }
                            }}
                        >
                            <DialogBody>
                                <Field label="Address">
                                    <MonoWithCopy value={row.address} />
                                </Field>
                                <Field
                                    label="Message"
                                    hint="Signed exactly as it stands here, spaces and line breaks included."
                                >
                                    <Textarea
                                        autoFocus
                                        rows={MESSAGE_ROWS}
                                        spellCheck={false}
                                        value={text}
                                        onChange={(e) => {
                                            setText(e.target.value)
                                        }}
                                    />
                                </Field>
                                <Callout tone="warn" heading="Sign only what you understand">
                                    A site can take your signature as a login or as your agreement
                                    to the text. Do not sign text from someone you do not trust.
                                </Callout>
                                <Field label="Password" error={isPasswordWrong ? failure : null}>
                                    <PasswordInput
                                        autoComplete="current-password"
                                        value={password}
                                        onChange={(e) => {
                                            setPassword(e.target.value)
                                            sign.reset()
                                        }}
                                    />
                                </Field>
                                {failure === null || isPasswordWrong ? null : (
                                    <Callout tone="danger" heading="Could not sign the message">
                                        {failure}
                                    </Callout>
                                )}
                            </DialogBody>
                            <DialogFooter>
                                <DialogClose
                                    render={
                                        <Button variant="secondary" disabled={sign.isPending} />
                                    }
                                >
                                    Cancel
                                </DialogClose>
                                <Button
                                    type="submit"
                                    isLoading={sign.isPending}
                                    disabled={text === "" || password === ""}
                                >
                                    Sign
                                </Button>
                            </DialogFooter>
                        </DialogForm>
                    ) : (
                        <>
                            <DialogBody>
                                <Field label="Address">
                                    <MonoWithCopy value={row.address} />
                                </Field>
                                <Field label="Message">
                                    <p className="max-h-40 scroll-y-2 font-mono text-body wrap-anywhere whitespace-pre-wrap select-text">
                                        {signed.text}
                                    </p>
                                </Field>
                                <Field label="Signature">
                                    <MonoWithCopy value={signed.signature} />
                                </Field>
                            </DialogBody>
                            <DialogFooter>
                                <DialogClose render={<Button variant="secondary" />}>
                                    Close
                                </DialogClose>
                            </DialogFooter>
                        </>
                    )}
                </DialogTransition>
            </DialogPopup>
        </Dialog>
    )
}
