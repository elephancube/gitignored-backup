// Short, dismissible messages in the corner (results of actions, errors).

export type ToastKind = "info" | "success" | "warning" | "error";

export interface ToastAction {
  label: string;
  run: () => void;
}

export interface Toast {
  id: number;
  kind: ToastKind;
  text: string;
  actions: ToastAction[];
}

class Toasts {
  items = $state<Toast[]>([]);
  #next = 1;

  push(kind: ToastKind, text: string, actions: ToastAction[] = [], timeoutMs?: number) {
    const id = this.#next++;
    this.items = [...this.items.slice(-4), { id, kind, text, actions }];
    // Toasts with actions stay until dismissed (or acted on).
    const ms = timeoutMs ?? (actions.length ? 0 : kind === "error" ? 12000 : 5000);
    if (ms > 0) setTimeout(() => this.dismiss(id), ms);
    return id;
  }

  dismiss(id: number) {
    this.items = this.items.filter((t) => t.id !== id);
  }

  info(text: string, actions?: ToastAction[]) {
    return this.push("info", text, actions);
  }
  success(text: string, actions?: ToastAction[]) {
    return this.push("success", text, actions);
  }
  warning(text: string, actions?: ToastAction[]) {
    return this.push("warning", text, actions);
  }
  error(text: string, actions?: ToastAction[]) {
    return this.push("error", text, actions);
  }
}

export const toast = new Toasts();
