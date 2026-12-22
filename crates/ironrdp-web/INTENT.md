<a id="drive-callback"></a>
## Drive request callback

Without a drive request callback, the session negotiates no drive redirection: a `drives` list fails the connection, and `addDrive` and `removeDrive` fail.
Nothing would answer the host's requests for a drive, and an unanswered request stalls the host for about 30 seconds.

<a id="adding-before-logon"></a>
## Adding a drive before logon

The page may add a drive at any point of the session, including before the user has logged on.
A drive added before logon is announced with the other devices once the user has logged on.
The page is not told when the user logs on, so refusing an earlier addition would leave it no point at which adding a drive is known to work.

<a id="announcement-answers"></a>
## Answers to drive announcements

The host's answer to an announcement goes to the printer backend when its device ID is a printer's, and otherwise reaches the page as a drive's answer.
This includes a drive removed before its answer arrives, which routing by the drives still served would hand to the printer backend.
A drive that cannot be announced, such as one whose device ID another device holds, is reported to the page as an answer with STATUS_UNSUCCESSFUL.
The session adds a drive after `invokeExtension` has returned, so this report is the only way the page learns that an addition failed, and it takes the form of a rejection so that the page handles both the same way.

<a id="removal"></a>
## Removing a drive

`removeDrive` withdraws only a drive the page announced, with `drives` at connect or `addDrive` during the session: for any other device ID, a printer's included, it sends nothing to the host.
A removed drive's device ID cannot be added again until its removal has gone to the host; once it has, the ID is free.
Until then the channel still holds the removed drive under that ID, so a drive added under it would be cancelled with the old one or served under the old name.
A drive the page removed is not announced again when the host restarts the channel, even if its removal had not gone to the host yet.
A removed drive's open files and unfinished directory listings end with it, so a drive added again under its device ID starts with none.
Otherwise the host could read the old drive's listings, or act on its handles, through the new drive, which may be another folder.

<a id="file-transfer"></a>
## Clipboard file transfer

The session offers file transfer to the host only when the page registered a callback that receives files or one that serves them.
Otherwise the host would offer files that nothing takes, and every copied file list would lock the host's clipboard for nothing.
A host's file list is fetched only for a page that receives files.
A page that only serves files still offers clipboard locking: the host's lock lets it finish reading one copy after the page has offered the next.
A host's request for file contents fails at once when the page does not serve files, because a paste on the host waits for the answer.
