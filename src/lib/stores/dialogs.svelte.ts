// Simple app-side dialogs (confirm / text input / passphrase), shown by
// DialogHost. Run prompts from the backend are separate (ConfirmHost).

export interface AskOptions {
  title: string;
  body?: string;
  /** Extra lines (e.g. a path) shown in monospace. */
  detail?: string;
  confirmLabel: string;
  danger?: boolean;
  /** Text input (returns the text). */
  input?: { label: string; value?: string; hint?: string };
  /** Password input (returns the passphrase). */
  password?: { label: string; hint?: string };
}

interface Pending extends AskOptions {
  resolve: (v: string | null) => void;
}

class Dialogs {
  current = $state<Pending | null>(null);

  /** Resolves to the entered text ("" for a plain confirmation) or null when cancelled. */
  ask(o: AskOptions): Promise<string | null> {
    this.current?.resolve(null);
    return new Promise((resolve) => {
      this.current = { ...o, resolve };
    });
  }

  async confirm(o: Omit<AskOptions, "input" | "password">): Promise<boolean> {
    return (await this.ask(o)) !== null;
  }

  close(v: string | null) {
    const c = this.current;
    this.current = null;
    c?.resolve(v);
  }
}

export const dialogs = new Dialogs();
