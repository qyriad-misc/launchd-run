{
	inputs = {
		nixpkgs = {
			url = "github:NixOS/nixpkgs/nixpkgs-unstable";
			flake = false;
		};
		flake-utils.url = "github:numtide/flake-utils";
		fenix = {
			url = "github:nix-community/fenix";
			flake = false;
		};
		qyriad-nur = {
			url = "github:Qyriad/nur-packages";
			flake = false;
		};
	};

	outputs = {
		self,
		nixpkgs,
		flake-utils,
		fenix,
		qyriad-nur,
	# No x86_64-darwin: Nixpkgs 26.05 was the last release to support it.
	}: flake-utils.lib.eachSystem [ "aarch64-darwin" ] (system: let
		pkgs = import nixpkgs { inherit system; config.checkMeta = true; };
		qpkgs = import qyriad-nur { inherit pkgs; };
		inherit (qpkgs) lib;
		fenixLib = import fenix { inherit pkgs; };

		launchd-run = import ./default.nix { inherit pkgs qpkgs; };
		devShell = import ./shell.nix { inherit pkgs qpkgs fenixLib launchd-run; };

		namedByStdenv = lib.mapAttrs' (stdenvName: value: {
			name = "${stdenvName}-launchd-run";
			inherit value;
		});
	in {
		packages = namedByStdenv launchd-run.byStdenv // {
			default = launchd-run;
			inherit launchd-run;
		};

		devShells = namedByStdenv devShell.byStdenv // {
			default = devShell;
		};

		checks = {
			package = launchd-run;
			clippy = launchd-run.tests.clippy;
		};
	});
}
