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

export function Badge({ children, class: className = "" }: { children: ComponentChildren; class?: string }) {
  return <span class={`ui-badge ${className}`.trim()}>{children}</span>;
}

/** Outline icons on one 24px grid, drawn with the same stroke everywhere. */
const ICONS = {
  all: "M3.5 6h6l2 2.500h9v10h-17z",
  photo: "M3.500 5h17v14h-17zM4 16.500l4.500-4.500 4 4 2.500-2.500 5 5M15.500 9.200h.01",
  video: "M3.500 6.500h12v11h-12zM15.500 10.500l5-2.500v8l-5-2.500",
  document: "M6 3.500h8l4 4v13H6zM14 3.500v4h4M9 12h6M9 15.500h6",
  audio: "M9 17.500V6l10-2v11.500M9 17.500a2.500 2.500 0 1 1-5 0 2.500 2.500 0 0 1 5 0zM19 15.500a2.500 2.500 0 1 1-5 0 2.500 2.500 0 0 1 5 0z",
  archive: "M4 4.500h16v4H4zM5.500 8.500v11h13v-11M10 12.500h4",
  code: "M8.500 7.500 4 12l4.500 4.500M15.500 7.500 20 12l-4.500 4.500",
  other: "M6 3.500h8l4 4v13H6zM14 3.500v4h4",
  people: "M12 11.500a3.500 3.500 0 1 0 0-7 3.500 3.500 0 0 0 0 7zM5 20c.6-3.600 3.400-5.500 7-5.500s6.400 1.900 7 5.500",
  trash: "M4.500 7h15M9 7V4h6v3M6.500 7l1 13h9l1-13M10 11v5M14 11v5",
  admin: "M12 3.500l7 2.800v5.200c0 4.300-2.900 7.300-7 9-4.100-1.700-7-4.700-7-9V6.300zM9 12l2.200 2.200L15.200 10",
  search: "M10.500 17a6.500 6.500 0 1 0 0-13 6.500 6.500 0 0 0 0 13zM15.300 15.300 20 20",
  upload: "M12 15.500V4M7.500 8.500 12 4l4.500 4.500M4.500 15v5h15v-5",
  close: "M6 6l12 12M18 6 6 18",
  check: "M5 12.500 10 17.500 19.500 7",
  left: "M14.500 5.500 8 12l6.500 6.500",
  right: "M9.500 5.500 16 12l-6.500 6.500",
  grid: "M4 4h6.500v6.500H4zM13.500 4H20v6.500h-6.500zM4 13.500h6.500V20H4zM13.500 13.500H20V20h-6.500z",
  list: "M4 6h16M4 12h16M4 18h16",
  more: "M5.500 12h.01M12 12h.01M18.500 12h.01",
  signout: "M10 4H4.500v16H10M9.500 12H20M16 8l4 4-4 4",
  play: "M8 5.500 18.500 12 8 18.500z",
} as const;

export type IconName = keyof typeof ICONS;

export function Icon({ name }: { name: IconName }) {
  return (
    <svg class={`icon icon-${name}`} viewBox="0 0 24 24" aria-hidden="true">
      <path d={ICONS[name]} />
    </svg>
  );
}

/** The garage: a roof over a sectional door. */
export function Logo() {
  return (
    <svg class="logo" viewBox="0 0 32 32" aria-hidden="true">
      <path class="logo-house" d="M16 2 30 10.500V30H2V10.500z" />
      <path class="logo-door" d="M8 14.500h16v3.200H8zM8 19.600h16v3.200H8zM8 24.700h16V30H8z" />
    </svg>
  );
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
        <div>
          <h2 id="alert-dialog-title">{title}</h2>
          <div class="muted">{description}</div>
        </div>
        <div class="alert-dialog-actions">
          <Button variant="outline" disabled={busy} onClick={onCancel}>{cancelLabel}</Button>
          <Button variant={confirmVariant} disabled={busy} onClick={onConfirm}>{busy ? "Working…" : confirmLabel}</Button>
        </div>
      </section>
    </div>
  );
}
