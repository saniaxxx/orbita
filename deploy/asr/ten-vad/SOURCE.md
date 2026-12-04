# TEN VAD source and licence

- Project: `TEN-framework/ten-vad`
- Tag: `v1.0-ONNX`
- Commit: `8e96899ba05a8e8c0e883ec7417e7a144bd9dec0`
- Tarball: `https://codeload.github.com/TEN-framework/ten-vad/tar.gz/8e96899ba05a8e8c0e883ec7417e7a144bd9dec0`
- Tarball SHA256: `4e4d3429c33f11346abd7f3f4292587f4bb7021be3d6e0b478e4be11889274a5`
- Prebuilt Linux x64 `libten_vad.so` SHA256:
  `5abfe6bf6e9a4fcea6b440240f0a9a0f431ab5006e48a4e16465ebe681ffd90f`
- Install target: `/opt/orbita/lib/libten_vad.so`
- Header: `/opt/orbita/include/ten_vad.h`
- Environment: `VAD=ten`, `TEN_VAD_LIB=/opt/orbita/lib/libten_vad.so`

The library is not committed to git. `install-ten-vad.sh` downloads the
pinned tarball, verifies both hashes, and installs the library, header and
licence files. If the pinned tarball is ever rebuilt, record the new archive
and library hashes in the script before changing `TEN_VAD_SHA256`.

The Linux x64 prebuilt is dynamically linked and needs `libc++.so.1` and
`libc++abi.so.1` from the Debian `libc++1` package. `install-ten-vad.sh
--check` runs `ldd` and reports them as missing instead of letting the service
fail at startup.

## Licence

TEN VAD is Apache-2.0 **with additional conditions from Agora**. The key
conditions, quoted from `LICENSE`:

1. You may not deploy ten-vad in a way that competes with Agora's offerings
   or allows others to compete with them, including enabling a third party
   to develop or deploy applications.
2. Deployment is allowed solely to create and enable your application(s) for
   your own benefit and the benefit of your direct end users. The optional
   notice is `Powered by ten-vad`.
3. Derivative works remain subject to this licence.

For orbita this is a private home deployment for the owner's direct end
users; no third-party application is enabled and no service competing with
Agora is offered. Keep `LICENSE` and `NOTICES` next to the deployed library
(`/opt/orbita/share/licenses/ten-vad/`) and in this repository.

`NOTICES` covers derived LPCNet code: BSD-2-Clause (Mozilla, 2017-2019) and
BSD-3-Clause (Mozilla, Jean-Marc Valin, Xiph.Org Foundation, Mark Borgerding).
Binary distribution requires reproducing those notices in the documentation
or accompanying materials; the installed `NOTICES` and the README satisfy
that for the orbita service.

The Rust `orbita-asr` crate is MPL-2.0; the TEN VAD library is loaded at
runtime and remains under its own licence.
