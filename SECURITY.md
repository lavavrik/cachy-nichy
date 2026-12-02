# Security

cachy-nichy starts a helper as root (`/usr/lib/cachy-nichy/cachy-nichy-helper`, through
`sudo`) that installs and removes packages and replaces files under `/etc`. A bug there
can matter, so please report security problems privately.

## Reporting

Use GitHub's private vulnerability reporting: the **Security** tab of this repository,
then **Report a vulnerability**. Please don't open a public issue for it.

Say what an attacker needs (a local user, a crafted package, a malicious AUR or news
feed, …), what they get, and the steps to reproduce. You should hear back within a week.

## Supported versions

Only the latest release and `main` get fixes.
