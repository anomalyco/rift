export interface Options {
  database?: string
}

export interface AtOptions extends Options {
  at?: string
}

export interface CreateOptions extends Options {
  from?: string
  name?: string
  into?: string
  copyAll?: boolean
  hooks?: boolean
}

export interface RemoveOptions extends AtOptions {
  all?: boolean
  hooks?: boolean
}

export interface OfOptions extends Options {
  of?: string
}

export interface ListOptions extends OfOptions {
  size?: boolean
}

export interface WorkspaceSize {
  path: string
  /** Bytes not shared with any clone, roughly what `remove` plus `gc` would free. */
  unsharedBytes: number
  /** True when sharing could not be measured exactly and `unsharedBytes` is an upper bound. */
  estimate: boolean
}

export type RiftErrorCode =
  | "io"
  | "database"
  | "walk"
  | "invalid_path"
  | "cow_unavailable"
  | "initialization_required"
  | "workspace_not_initialized"
  | "missing_marker"
  | "unsupported_entry"
  | "unsafe_git"
  | "not_managed"
  | "marker_mismatch"
  | "unknown_marker"
  | "already_exists"
  | "names_exhausted"
  | "missing_rift"
  | "inside_source"
  | "invalid_config"
  | "hook_failed"
  | "invalid_request"
  | "panic"
  | "serialization"

export class RiftError extends Error {
  code: RiftErrorCode
  path?: string
  hook?: "precreate" | "postcreate" | "preremove" | "postremove"
  committed?: boolean
  constructor(input: {
    code: RiftErrorCode
    message: string
    path?: string
    hook?: "precreate" | "postcreate" | "preremove" | "postremove"
    committed?: boolean
  })
}

export function init(options?: AtOptions): null
export function create(options?: CreateOptions): string
export function remove(options?: RemoveOptions & { all: true }): string[]
export function remove(options?: RemoveOptions): void
export function list(options: ListOptions & { size: true }): WorkspaceSize[]
export function list(options?: ListOptions & { size?: false }): string[]
export function ancestors(options?: OfOptions): string[]
export function gc(options?: Options): string[]
