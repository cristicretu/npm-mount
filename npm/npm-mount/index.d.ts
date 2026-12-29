export interface CommonOptions {
  casDir?: string;
  socket?: string;
  noLocalCache?: boolean;
  verbose?: boolean;
  cwd?: string;
  env?: NodeJS.ProcessEnv;
  stdio?: "pipe" | "inherit" | "ignore";
}

export interface UpOptions extends CommonOptions {
  lockfile?: string;
  mirror?: string;
  noMirror?: boolean;
  symlink?: boolean;
  actimeo?: number;
  concurrency?: number;
  mountConcurrency?: number;
}

export interface DetachOptions extends CommonOptions {
  all?: boolean;
}

export interface SyncOptions extends CommonOptions {
  all?: boolean;
  concurrency?: number;
}

export interface AddOptions extends CommonOptions {
  project?: string;
  dev?: boolean;
  concurrency?: number;
}

export interface RemoveOptions extends CommonOptions {
  project?: string;
  concurrency?: number;
}

export interface ResetOverlayOptions extends CommonOptions {
  all?: boolean;
}

export interface WarmOptions extends CommonOptions {
  lockfile?: string;
  concurrency?: number;
}

export function resolveBinaryPath(): string;
export function run(args: string[], opts?: CommonOptions): string;
export function up(projects: string | string[], opts?: UpOptions): string;
export function detach(projects?: string | string[], opts?: DetachOptions): string;
export function sync(projects?: string | string[], opts?: SyncOptions): string;
export function add(packages: string | string[], opts?: AddOptions): string;
export function remove(packages: string | string[], opts?: RemoveOptions): string;
export function resetOverlay(projects?: string | string[], opts?: ResetOverlayOptions): string;
export function warm(project?: string, opts?: WarmOptions): string;
export function status(opts?: CommonOptions): string;
export function prune(opts?: CommonOptions): string;
export function clean(opts?: CommonOptions): string;
export function stop(opts?: CommonOptions): string;
