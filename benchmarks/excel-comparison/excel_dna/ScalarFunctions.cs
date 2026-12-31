using System.Diagnostics;
using System.Threading;
using ExcelDna.Integration;

namespace ExcelComparison;

public static partial class Functions
{
    [ExcelFunction(Name = "BENCH.ID", IsThreadSafe = true)]
    public static double Identity(double value) => value;

    [ExcelFunction(Name = "BENCH.SUM2", IsThreadSafe = true)]
    public static double Sum2(double a, double b) => a + b;

    [ExcelFunction(Name = "BENCH.SUM4", IsThreadSafe = true)]
    public static double Sum4(double a, double b, double c, double d) => a + b + c + d;

    [ExcelFunction(Name = "BENCH.SUM8", IsThreadSafe = true)]
    public static double Sum8(double a, double b, double c, double d, double e, double f, double g, double h)
        => a + b + c + d + e + f + g + h;

    private static void Busy(int micros)
    {
        if (micros <= 0) return;
        long start = Stopwatch.GetTimestamp();
        long target = (long)(micros * (double)Stopwatch.Frequency / 1_000_000);
        while (Stopwatch.GetTimestamp() - start < target) Thread.SpinWait(1);
    }

    [ExcelFunction(Name = "BENCH.CPU", IsThreadSafe = true)]
    public static double Cpu(double value, int micros) { Busy(micros); return value; }

    [ExcelFunction(Name = "BENCH.ERRNUM", IsThreadSafe = true)]
    public static object Error(double value, int period)
        => period > 0 && (long)value % period == 0 ? ExcelError.ExcelErrorNum : value;
}
