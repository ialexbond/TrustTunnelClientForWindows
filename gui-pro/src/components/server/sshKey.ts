/** How the user signs in to a server over SSH. */
export type SshAuthMode = "password" | "key";

/** The key to sign in with: a file of this PC or the text of a pasted key, never both. */
export interface SshKeyInput {
  path: string;
  text: string;
}

export const NO_KEY: SshKeyInput = { path: "", text: "" };
