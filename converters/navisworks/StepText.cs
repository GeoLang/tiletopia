using System.Globalization;
using System.Text;
using IOScene;

namespace NavisworksToIfc;

static class StepText
{
    public static string Text(string? value)
    {
        if (string.IsNullOrEmpty(value))
        {
            return "$";
        }

        var step = new StringBuilder("'");
        foreach (char character in value)
        {
            step.Append(character switch
            {
                '\'' => "''",
                '\\' => @"\\",
                >= ' ' and <= '~' => character.ToString(),
                _ => $@"\X2\{(int)character:X4}\X0\",
            });
        }

        return step.Append('\'').ToString();
    }

    public static string Real(double value)
    {
        string text = value.ToString("R", CultureInfo.InvariantCulture);
        int exponent = text.IndexOf('E');
        return text.Contains('.') ? text
            : exponent < 0 ? text + "."
            : text.Insert(exponent, ".");
    }

    public static string Millionth(double value) => Real(Math.Round(value, 6));

    public static string Coordinates(Vector3d point) => $"({Real(point.X)},{Real(point.Y)},{Real(point.Z)})";

    public static string References(IEnumerable<int> ids) => $"({string.Join(',', ids.Select(id => $"#{id}"))})";
}
