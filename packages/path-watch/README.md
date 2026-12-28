# BMUX path watch

Hears from the operating system that something may have changed at some paths,
so that a program need not look at them again and again. It only says when to
look; what changed is found by looking. Where the system cannot tell, the caller
keeps looking on a timer. See the crate documentation for details.
