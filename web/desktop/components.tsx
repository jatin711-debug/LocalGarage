import type {
  ButtonHTMLAttributes,
  InputHTMLAttributes,
  ReactNode,
} from "react";

type ButtonVariant = "default" | "outline" | "ghost" | "destructive";
type ButtonSize = "default" | "sm" | "icon";

export function Button({
  variant = "default",
  size = "default",
  className = "",
  ...props
}: ButtonHTMLAttributes<HTMLButtonElement> & {
  variant?: ButtonVariant;
  size?: ButtonSize;
}) {
  return (
    <button
      className={`button button-${variant} button-${size} ${className}`.trim()}
      {...props}
    />
  );
}

export function Input({
  className = "",
  ...props
}: InputHTMLAttributes<HTMLInputElement>) {
  return <input className={`input ${className}`.trim()} {...props} />;
}

export function Card({
  children,
  className = "",
}: {
  children: ReactNode;
  className?: string;
}) {
  return <section className={`card ${className}`.trim()}>{children}</section>;
}

export function Badge({
  children,
  className = "",
}: {
  children: ReactNode;
  className?: string;
}) {
  return <span className={`badge ${className}`.trim()}>{children}</span>;
}

/** A local shadcn-style destructive confirmation dialog. */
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
  description: ReactNode;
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
      className="alert-dialog-backdrop"
      role="presentation"
      onMouseDown={(event) => {
        if (event.target === event.currentTarget && !busy) onCancel();
      }}
      onKeyDown={(event) => {
        if (event.key === "Escape" && !busy) onCancel();
      }}
    >
      <section
        className="alert-dialog"
        role="alertdialog"
        aria-modal="true"
        aria-labelledby="alert-dialog-title"
        onMouseDown={(event) => event.stopPropagation()}
      >
        <div className="alert-dialog-icon" aria-hidden="true">!</div>
        <div className="alert-dialog-copy">
          <h2 id="alert-dialog-title">{title}</h2>
          <div className="muted">{description}</div>
        </div>
        <div className="alert-dialog-actions">
          <Button variant="ghost" disabled={busy} onClick={onCancel}>{cancelLabel}</Button>
          <Button variant={confirmVariant} disabled={busy} onClick={onConfirm}>{busy ? "Working…" : confirmLabel}</Button>
        </div>
      </section>
    </div>
  );
}

export function Dialog({
  children,
  title,
  description,
  onClose,
  className = "",
}: {
  children: ReactNode;
  title: string;
  description?: string;
  onClose: () => void;
  className?: string;
}) {
  return (
    <div className="dialog-backdrop" onMouseDown={onClose}>
      <section
        className={`dialog ${className}`.trim()}
        onMouseDown={(event) => event.stopPropagation()}
      >
        <button
          className="dialog-close"
          onClick={onClose}
          aria-label={`Close ${title}`}
        >
          ×
        </button>
        <div className="dialog-heading">
          <p className="eyebrow">LOCALGARAGE</p>
          <h2>{title}</h2>
          {description && <p className="muted">{description}</p>}
        </div>
        {children}
      </section>
    </div>
  );
}

export function Icon({ name }: { name: string }) {
  return (
    <span className="icon" aria-hidden="true">
      {name}
    </span>
  );
}
