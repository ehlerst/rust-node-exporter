# rust-node-exporter.spec
#
# Binary-only RPM built by the release workflow from the pre-built,
# stripped release binary plus the systemd unit shipped in the repository.
# Version/Release are injected at build time:
#   rpmbuild --define "version 0.2.2" --define "release 1" ...
# so no edits to this file are needed at release time.

%global debug_package %{nil}

# Defaults so the spec still builds standalone; the release workflow
# overrides both with --define.
%{!?version:%define version 0.0.0}
%{!?release:%define release 1}

Name:           rust-node-exporter
Version:        %{version}
Release:        %{release}%{?dist}
Summary:        Minimal OTLP/gRPC-only Linux node exporter
License:        See https://github.com/ehlerst/rust-node-exporter
URL:            https://github.com/ehlerst/rust-node-exporter

Requires:       systemd

# The pre-built binary and the systemd unit live in %_sourcedir.
Source0:        rust-node-exporter
Source1:        rust-node-exporter.service

%description
rust-node-exporter is a minimal Linux node exporter that pushes
OpenTelemetry system metrics to an OTLP/gRPC collector. It exposes no
Prometheus HTTP endpoint and only reads /proc and /sys.

%prep
# Nothing to unpack: Source0/Source1 are plain files.

%build
# Nothing to compile: the release workflow produces the binary.

%install
install -d "%{buildroot}/%{_bindir}"
install -d "%{buildroot}/usr/lib/systemd/system"
install -m 0755 "%{SOURCE0}" "%{buildroot}/%{_bindir}/%{name}"
# The upstream unit runs /usr/local/bin/rust-node-exporter; this package
# installs the binary into /usr/bin, so patch ExecStart accordingly.
sed 's|ExecStart=/usr/local/bin/%{name}|ExecStart=/usr/bin/%{name}|' \
    "%{SOURCE1}" > "%{buildroot}/usr/lib/systemd/system/%{name}.service"

%files
%attr(0755, root, root) %{_bindir}/%{name}
%config(noreplace) /usr/lib/systemd/system/%{name}.service

%pre
# No pre-install actions required.

%post
systemctl daemon-reload >/dev/null 2>&1 || :
systemctl enable rust-node-exporter.service >/dev/null 2>&1 || :

%preun
# $1 = 1: upgrade in progress -> nothing to do here; %post reloads the unit.
# $1 = 0: package removal -> stop and disable the service.
if [ "$1" -eq 0 ]; then
    systemctl stop rust-node-exporter.service >/dev/null 2>&1 || :
    systemctl disable rust-node-exporter.service >/dev/null 2>&1 || :
fi

%postun
systemctl daemon-reload >/dev/null 2>&1 || :

%changelog
# Release entries are not maintained in-tree; the version and release are
# stamped by the release workflow via rpmbuild --define.
