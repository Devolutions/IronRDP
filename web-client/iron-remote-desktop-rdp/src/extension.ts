import { Extension } from '../../../crates/ironrdp-web/pkg/ironrdp_web';

/** What an extension holds, for a session in a worker: the WASM object can not leave the memory it was made in. */
export interface ExtensionParts {
    readonly ident: string;
    readonly value: unknown;
}

/** Whether the page loads the WASM module itself, which `Extension` needs. Unset until a function below says so. */
let wasmOnPage: boolean | undefined;

/** Holds from then on, because a page can have one component on `Backend` and another on a `workerBackend`. */
export function wasmIsLoaded(): void {
    wasmOnPage = true;
}

/** Holds until the page loads the WASM module itself. */
export function wasmIsOnlyInWorkers(): void {
    wasmOnPage ??= false;
}

const partsOf = new WeakMap<object, ExtensionParts>();

export function extension(ident: string, value: unknown): Extension {
    const parts = { ident, value };
    const made = wasmOnPage === false ? ({} as Extension) : new Extension(ident, value);
    partsOf.set(made, parts);
    return made;
}

/** The parts of an extension that one of this package's functions made. */
export function extensionParts(made: unknown): ExtensionParts | undefined {
    return typeof made === 'object' && made !== null ? partsOf.get(made) : undefined;
}
