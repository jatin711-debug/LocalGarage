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
