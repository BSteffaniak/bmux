# BMUX named pipe

Windows named pipes private to the current user: the security attributes every
server instance is created with (the current user as owner and sole grantee),
the owner check a client makes before speaking, and the connected client's
process id. See the crate documentation for details. The crate is empty on
other platforms.
