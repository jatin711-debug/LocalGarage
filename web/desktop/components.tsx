import { useLayoutEffect, useRef } from "react";
import type { ButtonHTMLAttributes, InputHTMLAttributes, ReactNode } from "react";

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

export function Input({ className = "", ...props }: InputHTMLAttributes<HTMLInputElement>) {
  return <input className={`input ${className}`.trim()} {...props} />;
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
  filters: "M4 7h9M17 7h3M4 17h3M11 17h9M13 7a2 2 0 1 0 4 0 2 2 0 1 0-4 0M7 17a2 2 0 1 0 4 0 2 2 0 1 0-4 0",
  search: "M10.500 17a6.500 6.500 0 1 0 0-13 6.500 6.500 0 0 0 0 13zM15.300 15.300 20 20",
  upload: "M12 15.500V4M7.500 8.500 12 4l4.500 4.500M4.500 15v5h15v-5",
  download: "M12 4v11.500M7.500 11l4.500 4.500 4.500-4.500M4.500 15v5h15v-5",
  close: "M6 6l12 12M18 6 6 18",
  check: "M5 12.500 10 17.500 19.500 7",
  left: "M14.500 5.500 8 12l6.500 6.500",
  right: "M9.500 5.500 16 12l-6.500 6.500",
  down: "M5.500 9.500 12 16l6.500-6.500",
  grid: "M4 4h6.500v6.500H4zM13.500 4H20v6.500h-6.500zM4 13.500h6.500V20H4zM13.500 13.500H20V20h-6.500z",
  list: "M4 6h16M4 12h16M4 18h16",
  more: "M5.500 12h.01M12 12h.01M18.500 12h.01",
  signout: "M10 4H4.500v16H10M9.500 12H20M16 8l4 4-4 4",
  play: "M8 5.500 18.500 12 8 18.500z",
  select: "M4 4h16v16H4zM8 12l3 3 5.500-6",
} as const;

export type IconName = keyof typeof ICONS;

export function Icon({ name }: { name: IconName }) {
  return (
    <svg className={`icon icon-${name}`} viewBox="0 0 24 24" aria-hidden="true">
      <path d={ICONS[name]} />
    </svg>
  );
}

/** The garage: a roof over a sectional door. */
export function Logo() {
  return (
    <svg className="logo" viewBox="0 0 32 32" aria-hidden="true">
      <path className="logo-house" d="M16 2 30 10.500V30H2V10.500z" />
      <path className="logo-door" d="M8 14.500h16v3.200H8zM8 19.600h16v3.200H8zM8 24.700h16V30H8z" />
    </svg>
  );
}

/** Opens as a native modal, so focus stays inside, Escape closes it and focus returns. */
export function Modal({
  label,
  className = "",
  onClose,
  children,
}: {
  label: string;
  className?: string;
  onClose: () => void;
  children: ReactNode;
}) {
  const ref = useRef<HTMLDialogElement>(null);
  // A layout effect closes the dialog while it is still on the page, which is what returns focus.
  useLayoutEffect(() => {
    const dialog = ref.current;
    dialog?.showModal();
    dialog?.querySelector<HTMLElement>("[data-autofocus]")?.focus();
    return () => dialog?.close();
  }, []);
  return (
    <dialog
      ref={ref}
      className={`modal ${className}`.trim()}
      aria-label={label}
      onCancel={(event) => {
        event.preventDefault();
        event.stopPropagation();
        onClose();
      }}
      onMouseDown={(event) => {
        event.stopPropagation();
        if (event.target === event.currentTarget) onClose();
      }}
    >
      {children}
    </dialog>
  );
}

/** Asks before something that changes or removes files. */
export function AlertDialog({
  open,
  title,
  description,
  confirmLabel = "Continue",
  confirmVariant = "destructive",
  busy = false,
  onConfirm,
  onCancel,
}: {
  open: boolean;
  title: string;
  description: ReactNode;
  confirmLabel?: string;
  confirmVariant?: ButtonVariant;
  busy?: boolean;
  onConfirm: () => void;
  onCancel: () => void;
}) {
  if (!open) return null;
  return (
    <Modal label={title} className="alert" onClose={() => { if (!busy) onCancel(); }}>
      <div className="alert-body">
        <h2>{title}</h2>
        <p>{description}</p>
        <div className="alert-actions">
          <Button variant="outline" disabled={busy} onClick={onCancel} data-autofocus>Cancel</Button>
          <Button variant={confirmVariant} disabled={busy} onClick={onConfirm}>{busy ? "Working…" : confirmLabel}</Button>
        </div>
      </div>
    </Modal>
  );
}

/** Says why a screen has nothing on it, and what to do next. */
export function Empty({ icon, title, text, children }: { icon: IconName; title: string; text: string; children?: ReactNode }) {
  return (
    <div className="empty">
      <Icon name={icon} />
      <h2>{title}</h2>
      <p>{text}</p>
      {children}
    </div>
  );
}
