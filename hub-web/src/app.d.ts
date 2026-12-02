declare global {
  namespace App {
    interface Locals {
      /** Better Auth user: from the session, else from the entrance identity of this request (hooks.server.ts, never fresh). */
      user: { id: string; email: string; name: string } | null;
      /** When the session was created (Unix ms): sign-in freshness for linking and mailbox keys. */
      sessionCreatedAt?: number | null;
    }
  }
}

export {};
