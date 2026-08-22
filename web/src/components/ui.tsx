import type { ComponentChildren, JSX } from "preact";

type ButtonVariant = "default" | "outline" | "ghost" | "destructive";
type ButtonSize = "default" | "sm";

export function Button({
  variant = "default",
  size = "default",
  class: className = "",
  ...props
}: JSX.ButtonHTMLAttributes<HTMLButtonElement> & {
  variant?: ButtonVariant;
  size?: ButtonSize;
}) {
  return (
    <button
      class={`ui-button ui-button-${variant} ui-button-${size} ${className}`.trim()}
      {...props}
    />
  );
}

export function Input({ class: className = "", ...props }: JSX.InputHTMLAttributes<HTMLInputElement>) {
  return <input class={`ui-input ${className}`.trim()} {...props} />;
}

export function Card({ children, class: className = "" }: { children: ComponentChildren; class?: string }) {
  return <section class={`ui-card ${className}`.trim()}>{children}</section>;
}

export function Badge({ children, class: className = "" }: { children: ComponentChildren; class?: string }) {
  return <span class={`ui-badge ${className}`.trim()}>{children}</span>;
}

/** A local shadcn-style destructive confirmation dialog for the embedded app. */
export function AlertDialog({
  open,
  title,
  description,
  confirmLabel = "Continue",
  cancelLabel = "Cancel",
  confirmVariant = "destructive",
  busy = false,
  onConfirm,
  onCancel,
}: {
  open: boolean;
  title: string;
  description: ComponentChildren;
  confirmLabel?: string;
  cancelLabel?: string;
  confirmVariant?: ButtonVariant;
  busy?: boolean;
  onConfirm: () => void;
  onCancel: () => void;
}) {
  if (!open) return null;
  return (
    <div
      class="alert-dialog-backdrop"
      role="presentation"
      onMouseDown={(event) => {
        if (event.target === event.currentTarget && !busy) onCancel();
      }}
      onKeyDown={(event) => {
        if (event.key === "Escape" && !busy) onCancel();
      }}
    >
      <section
        class="alert-dialog"
        role="alertdialog"
        aria-modal="true"
        aria-labelledby="alert-dialog-title"
        onMouseDown={(event) => event.stopPropagation()}
      >
        <div class="alert-dialog-icon" aria-hidden="true">!</div>
        <div class="alert-dialog-copy">
          <h2 id="alert-dialog-title">{title}</h2>
          <div class="muted">{description}</div>
        </div>
        <div class="alert-dialog-actions">
          <Button variant="ghost" disabled={busy} onClick={onCancel}>{cancelLabel}</Button>
          <Button variant={confirmVariant} disabled={busy} onClick={onConfirm}>{busy ? "Working…" : confirmLabel}</Button>
        </div>
      </section>
    </div>
  );
}
