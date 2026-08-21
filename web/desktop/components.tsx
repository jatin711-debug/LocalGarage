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
