# Update fixtures

Synthetic, for the `update::` tests. The secret halves of both keys were thrown away.

- `payload.bin`: stand-in for the release exe. `SHA256SUMS.txt` lists its SHA-256 under the name `kleaner-0.2.0-windows-x86_64.exe`.
- `SHA256SUMS.txt.minisig`: minisign signature of `SHA256SUMS.txt` made with the throwaway test key whose public half is `test.pub`.
- `other.pub`: a second, unrelated public key (the "wrong key" case).

After changing either file, make a new key with `rsign generate -E -W -p test.pub -s <test.key>` outside the repository and sign with `rsign sign -W -s <test.key> -x SHA256SUMS.txt.minisig -t "kleaner test" SHA256SUMS.txt`. `.gitattributes` turns off line-ending conversion, which would break the hash and signature.

The Linux fixture in `linux/` uses a separate throwaway Ed25519 key. Minisign 2.0.1 generated it with `-G -W -E` and signed the checksum list with default signing options. The private key was discarded. The signed payload is a shell script that checks the backup before confirming startup. A sibling file ending in `.fail` makes it exit without confirming.
