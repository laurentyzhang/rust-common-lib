// SPDX-License-Identifier: GPL-3.0
pragma solidity >=0.8.10;

// Ported from the Go repo's concurrent/test/unit/multiprocessor/multiprocessor.nonce.t.sol.

import "./Helpers.sol";

// The test runner sends the test functions in name order with consecutive sender nonces.
// Internal jobs must not consume those nonces.
contract MultiprocessorNonceIsolationTest is Parallel {
    function test01InternalJobsDoNotConsumeSenderNonce() public {
        require(allSucceeded(parallel(
            abi.encodeWithSignature("noOp()"),
            abi.encodeWithSignature("noOp()")
        )));
    }

    // This transaction uses the nonce right after test01's. It fails its nonce check if either
    // internal job incremented the sender's nonce.
    function test02FollowingTransactionUsesNextNonce() public {}

    function noOp() public {}
}
