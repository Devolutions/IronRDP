/**
 * What a server needs to authenticate the user, passed to a backend's credentials callback.
 * It is shared by the backends so that one prompt can serve them all.
 */
export type CredentialsRequirement = 'username' | 'password' | 'username-and-password';
