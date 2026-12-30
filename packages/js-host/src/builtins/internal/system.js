// The numbers operating systems use for errors, signals and flags. In the tables, a name has its
// numbers on Linux, macOS and Windows; one number is for all of them, and `-` is none.
(function (natives, require, process) {
  "use strict";
  const system = process.platform === "darwin" ? 1 : process.platform === "win32" ? 2 : 0;

  const table = (text) => {
    const all = { __proto__: null };
    for (const row of text.split(";")) {
      const [name, ...numbers] = row.trim().split(/\s+/);
      const number = numbers[numbers.length === 1 ? 0 : system];
      if (number !== "-") all[name] = Number(number);
    }
    return all;
  };

  const errno = table(`
    E2BIG 7; EACCES 13; EADDRINUSE 98 48 100; EADDRNOTAVAIL 99 49 101; EAFNOSUPPORT 97 47 102; EAGAIN 11 35 11; EALREADY 114 37 103; EBADF 9;
    EBADMSG 74 94 104; EBUSY 16; ECANCELED 125 89 105; ECHILD 10; ECONNABORTED 103 53 106; ECONNREFUSED 111 61 107; ECONNRESET 104 54 108;
    EDEADLK 35 11 36; EDESTADDRREQ 89 39 109; EDOM 33; EDQUOT 122 69 -; EEXIST 17; EFAULT 14; EFBIG 27; EHOSTUNREACH 113 65 110; EIDRM 43 90 111;
    EILSEQ 84 92 42; EINPROGRESS 115 36 112; EINTR 4; EINVAL 22; EIO 5; EISCONN 106 56 113; EISDIR 21; ELOOP 40 62 114; EMFILE 24; EMLINK 31;
    EMSGSIZE 90 40 115; EMULTIHOP 72 95 -; ENAMETOOLONG 36 63 38; ENETDOWN 100 50 116; ENETRESET 102 52 117; ENETUNREACH 101 51 118; ENFILE 23;
    ENOBUFS 105 55 119; ENODATA 61 96 120; ENODEV 19; ENOENT 2; ENOEXEC 8; ENOLCK 37 77 39; ENOLINK 67 97 121; ENOMEM 12; ENOMSG 42 91 122;
    ENOPROTOOPT 92 42 123; ENOSPC 28; ENOSR 63 98 124; ENOSTR 60 99 125; ENOSYS 38 78 40; ENOTCONN 107 57 126; ENOTDIR 20; ENOTEMPTY 39 66 41;
    ENOTSOCK 88 38 128; ENOTSUP 95 45 129; ENOTTY 25; ENXIO 6; EOPNOTSUPP 95 102 130; EOVERFLOW 75 84 132; EPERM 1; EPIPE 32; EPROTO 71 100 134;
    EPROTONOSUPPORT 93 43 135; EPROTOTYPE 91 41 136; ERANGE 34; EROFS 30; ESPIPE 29; ESRCH 3; ESTALE 116 70 -; ETIME 62 101 137;
    ETIMEDOUT 110 60 138; ETXTBSY 26 26 139; EWOULDBLOCK 11 35 140; EXDEV 18
  `);
  const signals = table(`
    SIGHUP 1; SIGINT 2; SIGQUIT 3; SIGILL 4; SIGTRAP 5 5 -; SIGABRT 6 6 22; SIGIOT 6 6 -; SIGBUS 7 10 -; SIGFPE 8; SIGKILL 9;
    SIGUSR1 10 30 -; SIGSEGV 11; SIGUSR2 12 31 -; SIGPIPE 13 13 -; SIGALRM 14 14 -; SIGTERM 15; SIGBREAK - - 21; SIGCHLD 17 20 -; SIGSTKFLT 16 - -;
    SIGCONT 18 19 -; SIGSTOP 19 17 -; SIGTSTP 20 18 -; SIGTTIN 21 21 -; SIGTTOU 22 22 -; SIGURG 23 16 -; SIGXCPU 24 24 -; SIGXFSZ 25 25 -;
    SIGVTALRM 26 26 -; SIGPROF 27 27 -; SIGWINCH 28; SIGIO 29 23 -; SIGPOLL 29 - -; SIGPWR 30 - -; SIGSYS 31 12 -; SIGINFO - 29 -
  `);
  const dlopen = system === 2 ? { __proto__: null } : table(`
    RTLD_LAZY 1 1 -; RTLD_NOW 2 2 -; RTLD_GLOBAL 256 8 -; RTLD_LOCAL 0 4 -; RTLD_DEEPBIND 8 - -
  `);
  const files = table(`
    UV_FS_SYMLINK_DIR 1; UV_FS_SYMLINK_JUNCTION 2; O_RDONLY 0; O_WRONLY 1; O_RDWR 2; UV_DIRENT_UNKNOWN 0; UV_DIRENT_FILE 1; UV_DIRENT_DIR 2;
    UV_DIRENT_LINK 3; UV_DIRENT_FIFO 4; UV_DIRENT_SOCKET 5; UV_DIRENT_CHAR 6; UV_DIRENT_BLOCK 7; S_IFMT 61440; S_IFREG 32768; S_IFDIR 16384;
    S_IFCHR 8192; S_IFBLK 24576 24576 -; S_IFIFO 4096 4096 -; S_IFLNK 40960 40960 -; S_IFSOCK 49152 49152 -; O_CREAT 64 512 256;
    O_EXCL 128 2048 1024; UV_FS_O_FILEMAP 0 - -; O_NOCTTY 256 131072 -; O_TRUNC 512 1024 512; O_APPEND 1024 8 8; O_DIRECTORY 65536 1048576 -;
    O_NOATIME 262144 - -; O_NOFOLLOW 131072 256 -; O_SYNC 1052672 128 -; O_DSYNC 4096 4194304 -; O_DIRECT 16384 - -; O_NONBLOCK 2048 4 -;
    S_IRWXU 448 448 -; S_IRUSR 256 256 -; S_IWUSR 128 128 -; S_IXUSR 64 64 -; S_IRWXG 56 56 -; S_IRGRP 32 32 -; S_IWGRP 16 16 -; S_IXGRP 8 8 -;
    S_IRWXO 7 7 -; S_IROTH 4 4 -; S_IWOTH 2 2 -; S_IXOTH 1 1 -; F_OK 0; R_OK 4; W_OK 2; X_OK 1; UV_FS_COPYFILE_EXCL 1; COPYFILE_EXCL 1;
    UV_FS_COPYFILE_FICLONE 2; COPYFILE_FICLONE 2; UV_FS_COPYFILE_FICLONE_FORCE 4; COPYFILE_FICLONE_FORCE 4
  `);
  if (system === 0 && process.arch === "arm64") Object.assign(files, table("O_DIRECTORY 16384; O_NOFOLLOW 32768; O_DIRECT 65536"));
  const priority = {
    __proto__: null, PRIORITY_LOW: 19, PRIORITY_BELOW_NORMAL: 10, PRIORITY_NORMAL: 0, PRIORITY_ABOVE_NORMAL: -7, PRIORITY_HIGH: -14, PRIORITY_HIGHEST: -20,
  };

  // The errors of system calls as Node names and numbers them: `[number, [name, message]]`.
  const errors = new Map();
  for (const row of `
    E2BIG -7 -7 -4093 argument list too long; EACCES -13 -13 -4092 permission denied; EADDRINUSE -98 -48 -4091 address already in use;
    EADDRNOTAVAIL -99 -49 -4090 address not available; EAFNOSUPPORT -97 -47 -4089 address family not supported;
    EAGAIN -11 -35 -4088 resource temporarily unavailable; EAI_ADDRFAMILY -3000 address family not supported; EAI_AGAIN -3001 temporary failure;
    EAI_BADFLAGS -3002 bad ai_flags value; EAI_BADHINTS -3013 invalid value for hints; EAI_CANCELED -3003 request canceled;
    EAI_FAIL -3004 permanent failure; EAI_FAMILY -3005 ai_family not supported; EAI_MEMORY -3006 out of memory; EAI_NODATA -3007 no address;
    EAI_NONAME -3008 unknown node or service; EAI_OVERFLOW -3009 argument buffer overflow; EAI_PROTOCOL -3014 resolved protocol is unknown;
    EAI_SERVICE -3010 service not available for socket type; EAI_SOCKTYPE -3011 socket type not supported;
    EALREADY -114 -37 -4084 connection already in progress; EBADF -9 -9 -4083 bad file descriptor; EBUSY -16 -16 -4082 resource busy or locked;
    ECANCELED -125 -89 -4081 operation canceled; ECHARSET -4080 invalid Unicode character;
    ECONNABORTED -103 -53 -4079 software caused connection abort; ECONNREFUSED -111 -61 -4078 connection refused;
    ECONNRESET -104 -54 -4077 connection reset by peer; EDESTADDRREQ -89 -39 -4076 destination address required;
    EEXIST -17 -17 -4075 file already exists; EFAULT -14 -14 -4074 bad address in system call argument; EFBIG -27 -27 -4036 file too large;
    EHOSTUNREACH -113 -65 -4073 host is unreachable; EINTR -4 -4 -4072 interrupted system call; EINVAL -22 -22 -4071 invalid argument;
    EIO -5 -5 -4070 i/o error; EISCONN -106 -56 -4069 socket is already connected; EISDIR -21 -21 -4068 illegal operation on a directory;
    ELOOP -40 -62 -4067 too many symbolic links encountered; EMFILE -24 -24 -4066 too many open files; EMSGSIZE -90 -40 -4065 message too long;
    ENAMETOOLONG -36 -63 -4064 name too long; ENETDOWN -100 -50 -4063 network is down; ENETUNREACH -101 -51 -4062 network is unreachable;
    ENFILE -23 -23 -4061 file table overflow; ENOBUFS -105 -55 -4060 no buffer space available; ENODEV -19 -19 -4059 no such device;
    ENOENT -2 -2 -4058 no such file or directory; ENOMEM -12 -12 -4057 not enough memory; ENONET -64 - -4056 machine is not on the network;
    ENOPROTOOPT -92 -42 -4035 protocol not available; ENOSPC -28 -28 -4055 no space left on device;
    ENOSYS -38 -78 -4054 function not implemented; ENOTCONN -107 -57 -4053 socket is not connected; ENOTDIR -20 -20 -4052 not a directory;
    ENOTEMPTY -39 -66 -4051 directory not empty; ENOTSOCK -88 -38 -4050 socket operation on non-socket;
    ENOTSUP -95 -45 -4049 operation not supported on socket; EOVERFLOW -75 -84 -4026 value too large for defined data type;
    EPERM -1 -1 -4048 operation not permitted; EPIPE -32 -32 -4047 broken pipe; EPROTO -71 -100 -4046 protocol error;
    EPROTONOSUPPORT -93 -43 -4045 protocol not supported; EPROTOTYPE -91 -41 -4044 protocol wrong type for socket;
    ERANGE -34 -34 -4034 result too large; EROFS -30 -30 -4043 read-only file system;
    ESHUTDOWN -108 -58 -4042 cannot send after transport endpoint shutdown; ESPIPE -29 -29 -4041 invalid seek; ESRCH -3 -3 -4040 no such process;
    ETIMEDOUT -110 -60 -4039 connection timed out; ETXTBSY -26 -26 -4038 text file is busy; EXDEV -18 -18 -4037 cross-device link not permitted;
    UNKNOWN -4094 unknown error; EOF -4095 end of file; ENXIO -6 -6 -4033 no such device or address; EMLINK -31 -31 -4032 too many links;
    EHOSTDOWN -112 -64 -4031 host is down; EREMOTEIO -121 - -4030 remote I/O error; ENOTTY -25 -25 -4029 inappropriate ioctl for device;
    EFTYPE -4028 -79 -4028 inappropriate file type or format; EILSEQ -84 -92 -4027 illegal byte sequence;
    ESOCKTNOSUPPORT -94 -44 -4025 socket type not supported; ENODATA -61 -96 -4024 no data available;
    EUNATCH -49 - -4023 protocol driver not attached; ENOEXEC -8 -8 -4022 exec format error
  `.split(";")) {
    const [, name, first, second, third, message] = /^\s*(\w+) (\S+)(?: (-\d*) (-\d*))? (.*?)\s*$/s.exec(row);
    const number = [first, second ?? first, third ?? first][system];
    if (number !== "-") errors.set(Number(number), [name, message]);
  }

  const freeze = Object.freeze;
  return {
    errors,
    files,
    // How names are looked up (`AI_ADDRCONFIG`, ...).
    hints: freeze(system === 0 ? { ADDRCONFIG: 32, ALL: 16, V4MAPPED: 8 } : { ADDRCONFIG: 1024, ALL: 256, V4MAPPED: 2048 }),
    os: freeze({ __proto__: null, UV_UDP_REUSEADDR: 4, dlopen: freeze(dlopen), errno: freeze(errno), signals: freeze(signals), priority: freeze(priority) }),
  };
})
