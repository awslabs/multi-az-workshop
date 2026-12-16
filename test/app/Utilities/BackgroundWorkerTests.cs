// Copyright Amazon.com, Inc. or its affiliates. All Rights Reserved.
// SPDX-License-Identifier: Apache-2.0

using Xunit;
using Moq;
using BAMCIS.MultiAZApp.Utilities;

namespace BAMCIS.MultiAZApp.Tests.Utilities
{
    public class BackgroundWorkerTests
    {
        [Fact]
        public void Constructor_WithWorker_CreatesInstance()
        {
            var mockWorker = new Mock<IWorker>();

            var backgroundWorker = new BackgroundWorker(mockWorker.Object);

            Assert.NotNull(backgroundWorker);
        }

        [Fact]
        public async Task ExecuteAsync_CallsWorkerDoWork()
        {
            var mockWorker = new Mock<IWorker>();
            var cts = new CancellationTokenSource();
            
            mockWorker.Setup(w => w.DoWork(It.IsAny<CancellationToken>()))
                .Returns(Task.CompletedTask);

            var backgroundWorker = new BackgroundWorker(mockWorker.Object);

            // Since .NET 10, StartAsync runs all of ExecuteAsync on a background thread, so wait for it.
            await backgroundWorker.StartAsync(cts.Token);
            await backgroundWorker.ExecuteTask.WaitAsync(TimeSpan.FromSeconds(5));
            await backgroundWorker.StopAsync(CancellationToken.None);

            mockWorker.Verify(w => w.DoWork(It.IsAny<CancellationToken>()), Times.Once);
        }
    }
}
